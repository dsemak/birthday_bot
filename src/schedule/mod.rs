//! Pure reminder schedule: when a slot fires, which local dates are due, and
//! on which date a birthday is observed.
//!
//! No I/O, no state and no logging; the [`engine`] feeds it the current
//! instant and the chat settings. Every local date gets exactly one slot,
//! even across DST gaps and skipped calendar days.

pub mod engine;
pub mod message;

use chrono::{DateTime, Datelike, Days, LocalResult, NaiveDate, NaiveDateTime, NaiveTime};
use chrono::{Offset, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;

use crate::domain::date::is_leap_year;
use crate::domain::{DayMonth, Feb29Policy};

/// Last valid `notify_minute` (23:59); larger values are clamped to it.
const MAX_NOTIFY_MINUTE: u16 = 24 * 60 - 1;

/// How far past a non-existent local time [`slot_instant`] searches.
///
/// DST gaps are at most 2 hours; the extra width covers wholly skipped
/// dates (Pacific/Apia, 30.12.2011).
const GAP_SEARCH_MINUTES: i64 = 26 * 60;

/// UTC instant of the reminder slot of `local_date` in `tz`.
///
/// In a DST fold the earlier instant is taken; in a DST gap the first
/// existing local minute after it (`LocalResult::earliest()` would drop the
/// slot). The result is non-decreasing in `local_date`, which the engine
/// relies on.
pub fn slot_instant(local_date: NaiveDate, notify_minute: u16, tz: Tz) -> DateTime<Utc> {
    let minute = u32::from(notify_minute.min(MAX_NOTIFY_MINUTE));
    let time = NaiveTime::from_hms_opt(minute / 60, minute % 60, 0).unwrap_or(NaiveTime::MIN);
    let local = local_date.and_time(time);
    for step in 0..=GAP_SEARCH_MINUTES {
        let Some(candidate) = local.checked_add_signed(TimeDelta::minutes(step)) else {
            break;
        };
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(instant) | LocalResult::Ambiguous(instant, _) => {
                return instant.with_timezone(&Utc);
            }
            LocalResult::None => {}
        }
    }
    fallback_instant(local, tz)
}

/// Last resort of [`slot_instant`], unreachable with real zone data.
fn fallback_instant(local: NaiveDateTime, tz: Tz) -> DateTime<Utc> {
    let offset = tz.offset_from_utc_datetime(&local).fix();
    let utc = local
        .checked_sub_signed(TimeDelta::seconds(i64::from(offset.local_minus_utc())))
        .unwrap_or(local);
    Utc.from_utc_datetime(&utc)
}

/// Date on which a birthday on `day`.`month` is observed in `year` under
/// the 29 February policy; the `occurrence_date` of the idempotency key.
///
/// `None` for a non-calendar day (corrupt data for the engine) or a year
/// out of the `chrono` range.
pub fn occurrence_date(day: u8, month: u8, year: i32, policy: Feb29Policy) -> Option<NaiveDate> {
    DayMonth::new(u32::from(day), u32::from(month))
        .ok()?
        .occurrence_in_year(year, policy)
}

/// Birthday date reminded in the slot of `slot_date` with `days_before`;
/// `None` only past the end of the `chrono` range.
pub fn target_date(slot_date: NaiveDate, days_before: u8) -> Option<NaiveDate> {
    slot_date.checked_add_days(Days::new(u64::from(days_before)))
}

/// Whether 29 February records are also observed on `target`: on 28.02 or
/// 01.03 of a non-leap year, depending on the policy.
pub fn feb29_observed_on(target: NaiveDate, policy: Feb29Policy) -> bool {
    if is_leap_year(target.year()) {
        return false;
    }
    match policy {
        Feb29Policy::Feb28 => target.month() == 2 && target.day() == 28,
        Feb29Policy::Mar1 => target.month() == 3 && target.day() == 1,
    }
}

/// Never processed dates older than `catch_up_days`; a range, so a chat idle
/// for years costs nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippedRange {
    /// First skipped date.
    pub first: NaiveDate,
    /// Last skipped date, inclusive.
    pub last: NaiveDate,
}

impl SkippedRange {
    /// Number of skipped dates.
    pub fn days(&self) -> u64 {
        let span = self.last.signed_duration_since(self.first).num_days();
        u64::try_from(span).map_or(0, |days| days.saturating_add(1))
    }
}

/// Result of [`plan_slots`]; the default is the empty plan.
#[derive(Default)]
pub struct SlotPlan {
    /// Dates whose slots must be processed now, oldest first.
    pub due: Vec<NaiveDate>,
    /// Unprocessed dates older than the catch-up window; they get no delivery.
    pub skipped_too_old: Option<SkippedRange>,
}

impl std::fmt::Debug for SlotPlan {
    /// Prints only the number of due dates.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotPlan")
            .field("due", &self.due.len())
            .field("skipped_too_old", &self.skipped_too_old)
            .finish()
    }
}

impl SlotPlan {
    /// Last due date, or else the last skipped date: the new
    /// `last_processed_date`, so skipped dates are reported once.
    pub fn processed_through(&self) -> Option<NaiveDate> {
        self.due
            .last()
            .copied()
            .or(self.skipped_too_old.map(|range| range.last))
    }

    /// Nothing to do and nothing to report.
    pub fn is_empty(&self) -> bool {
        self.due.is_empty() && self.skipped_too_old.is_none()
    }
}

/// Plans the slots of one chat at `now`.
///
/// Candidates are `max(last_processed + 1, today − catch_up_days) ..= today`
/// in local dates; a candidate is due once its slot is not after `now`.
/// Older unprocessed dates are reported as skipped. A chat never processed
/// starts at `today − catch_up_days` without skipped dates.
pub fn plan_slots(
    now: DateTime<Utc>,
    tz: Tz,
    notify_minute: u16,
    last_processed: Option<NaiveDate>,
    catch_up_days: u8,
) -> SlotPlan {
    let today = now.with_timezone(&tz).date_naive();
    let window_start = today
        .checked_sub_days(Days::new(u64::from(catch_up_days)))
        .unwrap_or(NaiveDate::MIN);
    let after_processed = match last_processed {
        Some(date) => match date.succ_opt() {
            Some(next) => Some(next),
            // `last_processed` is the last representable date: nothing left.
            None => return SlotPlan::default(),
        },
        None => None,
    };

    let skipped_too_old = after_processed.and_then(|first| {
        let last = window_start.pred_opt()?;
        (first <= last).then_some(SkippedRange { first, last })
    });

    let start = after_processed.map_or(window_start, |first| first.max(window_start));
    let due = start
        .iter_days()
        .take_while(|date| *date <= today)
        .filter(|date| slot_instant(*date, notify_minute, tz) <= now)
        .collect();

    SlotPlan {
        due,
        skipped_too_old,
    }
}

/// `last_processed_date` for a chat that resumes: `today − 1` if today's
/// slot is still ahead, else `today`, so the days away are never sent.
pub fn resume_last_processed(now: DateTime<Utc>, tz: Tz, notify_minute: u16) -> NaiveDate {
    let today = now.with_timezone(&tz).date_naive();
    if now < slot_instant(today, notify_minute, tz) {
        today.pred_opt().unwrap_or(today)
    } else {
        today
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    /// Local dates whose slots are due at `now`.
    fn due_slots(
        now: DateTime<Utc>,
        tz: Tz,
        notify_minute: u16,
        last_processed: Option<NaiveDate>,
        catch_up_days: u8,
    ) -> Vec<NaiveDate> {
        plan_slots(now, tz, notify_minute, last_processed, catch_up_days).due
    }

    fn utc(y: i32, m: u32, day: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, day, h, min, 0).unwrap()
    }

    fn tz(name: &str) -> Tz {
        name.parse().unwrap()
    }

    fn hm(h: u16, m: u16) -> u16 {
        h * 60 + m
    }

    // ---- slot_instant -------------------------------------------------

    #[test]
    fn slot_table_across_offsets() {
        // (zone, local date, notify time, expected UTC)
        let table: &[(&str, NaiveDate, u16, DateTime<Utc>)] = &[
            // Vladivostok 07:00 is 21:00 UTC the day before.
            (
                "Asia/Vladivostok",
                d(2026, 11, 23),
                hm(7, 0),
                utc(2026, 11, 22, 21, 0),
            ),
            // 10:00 MSK is 07:00 UTC.
            (
                "Europe/Moscow",
                d(2026, 11, 22),
                hm(10, 0),
                utc(2026, 11, 22, 7, 0),
            ),
            ("UTC", d(2026, 11, 22), hm(9, 0), utc(2026, 11, 22, 9, 0)),
            // UTC−12 (POSIX sign is inverted in Etc/ names).
            (
                "Etc/GMT+12",
                d(2026, 11, 22),
                hm(0, 0),
                utc(2026, 11, 22, 12, 0),
            ),
            (
                "Etc/GMT+12",
                d(2026, 11, 22),
                hm(23, 59),
                utc(2026, 11, 23, 11, 59),
            ),
            // UTC+14.
            (
                "Pacific/Kiritimati",
                d(2026, 11, 22),
                hm(0, 0),
                utc(2026, 11, 21, 10, 0),
            ),
            (
                "Etc/GMT-14",
                d(2026, 11, 22),
                hm(9, 0),
                utc(2026, 11, 21, 19, 0),
            ),
            // Half-hour and 45-minute offsets.
            (
                "Asia/Kolkata",
                d(2026, 11, 22),
                hm(9, 0),
                utc(2026, 11, 22, 3, 30),
            ),
            (
                "Asia/Kathmandu",
                d(2026, 11, 22),
                hm(9, 0),
                utc(2026, 11, 22, 3, 15),
            ),
            // Sao Paulo today: −03, no DST since 2019.
            (
                "America/Sao_Paulo",
                d(2026, 11, 22),
                hm(10, 0),
                utc(2026, 11, 22, 13, 0),
            ),
        ];
        for (zone, date, minute, expected) in table {
            assert_eq!(
                slot_instant(*date, *minute, tz(zone)),
                *expected,
                "{zone} {date} {minute}"
            );
        }
    }

    #[test]
    fn midnight_slot_belongs_to_its_own_date() {
        let slot = slot_instant(d(2026, 11, 22), 0, tz("Europe/Moscow"));
        assert_eq!(slot, utc(2026, 11, 21, 21, 0));
        assert_eq!(
            slot.with_timezone(&tz("Europe/Moscow")).date_naive(),
            d(2026, 11, 22)
        );
    }

    #[test]
    fn berlin_gap_moves_to_first_existing_minute() {
        // 29.03.2026: 02:00 CET → 03:00 CEST.
        let berlin = tz("Europe/Berlin");
        let day = d(2026, 3, 29);
        assert_eq!(
            slot_instant(day, hm(1, 59), berlin),
            utc(2026, 3, 29, 0, 59)
        );
        assert_eq!(slot_instant(day, hm(2, 0), berlin), utc(2026, 3, 29, 1, 0));
        // 02:30 is sent at 03:00 local time.
        let slot = slot_instant(day, hm(2, 30), berlin);
        assert_eq!(slot, utc(2026, 3, 29, 1, 0));
        assert_eq!(
            slot.with_timezone(&berlin).time(),
            NaiveTime::from_hms_opt(3, 0, 0).unwrap()
        );
        assert_eq!(slot_instant(day, hm(3, 0), berlin), utc(2026, 3, 29, 1, 0));
        assert_eq!(slot_instant(day, hm(3, 1), berlin), utc(2026, 3, 29, 1, 1));
    }

    #[test]
    fn gap_is_not_lost_unlike_earliest() {
        let berlin = tz("Europe/Berlin");
        let local = d(2026, 3, 29).and_hms_opt(2, 30, 0).unwrap();
        assert_eq!(berlin.from_local_datetime(&local).earliest(), None);
        // The pure function still yields an instant on that date.
        let slot = slot_instant(d(2026, 3, 29), hm(2, 30), berlin);
        assert_eq!(slot.with_timezone(&berlin).date_naive(), d(2026, 3, 29));
    }

    #[test]
    fn berlin_fold_takes_earlier_instant() {
        // 25.10.2026: 03:00 CEST → 02:00 CET, 02:00–02:59 happens twice.
        let berlin = tz("Europe/Berlin");
        let day = d(2026, 10, 25);
        assert_eq!(
            slot_instant(day, hm(2, 30), berlin),
            utc(2026, 10, 25, 0, 30)
        );
        assert_eq!(slot_instant(day, hm(2, 0), berlin), utc(2026, 10, 25, 0, 0));
        assert_eq!(slot_instant(day, hm(3, 0), berlin), utc(2026, 10, 25, 2, 0));
        assert_eq!(
            slot_instant(day, hm(1, 59), berlin),
            utc(2026, 10, 24, 23, 59)
        );
    }

    #[test]
    fn sao_paulo_historic_midnight_gap_and_fold() {
        let sp = tz("America/Sao_Paulo");
        // 04.11.2018: 00:00 −03 → 01:00 −02, midnight does not exist.
        assert_eq!(slot_instant(d(2018, 11, 4), 0, sp), utc(2018, 11, 4, 3, 0));
        assert_eq!(
            slot_instant(d(2018, 11, 4), hm(0, 30), sp),
            utc(2018, 11, 4, 3, 0)
        );
        assert_eq!(
            slot_instant(d(2018, 11, 4), hm(1, 0), sp),
            utc(2018, 11, 4, 3, 0)
        );
        // 18.02.2018: 00:00 −02 → 23:00 −03 on the 17th; 23:30 happens
        // twice on the 17th, the earlier one is −02.
        assert_eq!(
            slot_instant(d(2018, 2, 17), hm(23, 30), sp),
            utc(2018, 2, 18, 1, 30)
        );
    }

    #[test]
    fn lord_howe_half_hour_shift() {
        let lh = tz("Australia/Lord_Howe");
        // 04.10.2026: 02:00 +10:30 → 02:30 +11.
        assert_eq!(
            slot_instant(d(2026, 10, 4), hm(2, 15), lh),
            utc(2026, 10, 3, 15, 30)
        );
        assert_eq!(
            slot_instant(d(2026, 10, 4), hm(2, 30), lh),
            utc(2026, 10, 3, 15, 30)
        );
        // 05.04.2026: 02:00 +11 → 01:30 +10:30; 01:45 happens twice.
        assert_eq!(
            slot_instant(d(2026, 4, 5), hm(1, 45), lh),
            utc(2026, 4, 4, 14, 45)
        );
        assert_eq!(
            slot_instant(d(2026, 4, 5), hm(2, 0), lh),
            utc(2026, 4, 4, 15, 30)
        );
    }

    #[test]
    fn skipped_calendar_day_maps_to_next_existing_minute() {
        // Samoa skipped 30.12.2011: 29.12 23:59:59 −10 → 31.12 00:00 +14.
        let apia = tz("Pacific/Apia");
        let skipped = slot_instant(d(2011, 12, 30), hm(10, 0), apia);
        assert_eq!(skipped, utc(2011, 12, 30, 10, 0));
        let before = slot_instant(d(2011, 12, 29), hm(10, 0), apia);
        let after = slot_instant(d(2011, 12, 31), hm(10, 0), apia);
        assert!(before < skipped && skipped < after);
        // At minute 0 the skipped date shares its slot with the next date.
        assert_eq!(
            slot_instant(d(2011, 12, 30), 0, apia),
            slot_instant(d(2011, 12, 31), 0, apia)
        );
    }

    #[test]
    fn notify_minute_out_of_range_is_clamped() {
        let utc_tz = tz("UTC");
        assert_eq!(
            slot_instant(d(2026, 11, 22), 1440, utc_tz),
            utc(2026, 11, 22, 23, 59)
        );
        assert_eq!(
            slot_instant(d(2026, 11, 22), u16::MAX, utc_tz),
            utc(2026, 11, 22, 23, 59)
        );
    }

    #[test]
    fn slot_never_panics_at_date_range_edges() {
        for zone in ["UTC", "Pacific/Kiritimati", "Etc/GMT+12", "Europe/Berlin"] {
            let _ = slot_instant(NaiveDate::MIN, MAX_NOTIFY_MINUTE, tz(zone));
            let _ = slot_instant(NaiveDate::MAX, MAX_NOTIFY_MINUTE, tz(zone));
            let _ = slot_instant(NaiveDate::MAX, 0, tz(zone));
        }
    }

    #[test]
    fn slots_strictly_increase_every_day() {
        let zones = [
            "UTC",
            "Etc/GMT+12",
            "Pacific/Kiritimati",
            "Europe/Berlin",
            "Europe/Moscow",
            "America/Sao_Paulo",
            "America/New_York",
            "Australia/Lord_Howe",
            "Pacific/Chatham",
            "Asia/Vladivostok",
        ];
        let minutes = [0, hm(0, 30), hm(1, 30), hm(2, 0), hm(2, 30), hm(23, 59)];
        for zone in zones {
            let zone_tz = tz(zone);
            for minute in minutes {
                let mut previous = slot_instant(d(2017, 12, 31), minute, zone_tz);
                for date in d(2018, 1, 1)
                    .iter_days()
                    .take_while(|x| *x <= d(2028, 12, 31))
                {
                    let slot = slot_instant(date, minute, zone_tz);
                    assert!(slot > previous, "{zone} {minute} {date}");
                    // The slot lies on its own local date.
                    assert_eq!(slot.with_timezone(&zone_tz).date_naive(), date);
                    previous = slot;
                }
            }
        }
    }

    // ---- 29 February ---------------------------------------------------

    #[test]
    fn occurrence_date_feb29_policies() {
        use Feb29Policy::{Feb28, Mar1};
        assert_eq!(occurrence_date(29, 2, 2027, Feb28), Some(d(2027, 2, 28)));
        assert_eq!(occurrence_date(29, 2, 2027, Mar1), Some(d(2027, 3, 1)));
        assert_eq!(occurrence_date(29, 2, 2028, Feb28), Some(d(2028, 2, 29)));
        assert_eq!(occurrence_date(29, 2, 2028, Mar1), Some(d(2028, 2, 29)));
        // 2100 is not leap, 2000 is.
        assert_eq!(occurrence_date(29, 2, 2100, Feb28), Some(d(2100, 2, 28)));
        assert_eq!(occurrence_date(29, 2, 2000, Mar1), Some(d(2000, 2, 29)));
        // Other dates are unaffected.
        assert_eq!(occurrence_date(28, 2, 2027, Mar1), Some(d(2027, 2, 28)));
        assert_eq!(occurrence_date(1, 3, 2027, Feb28), Some(d(2027, 3, 1)));
        assert_eq!(occurrence_date(31, 12, 2027, Feb28), Some(d(2027, 12, 31)));
    }

    #[test]
    fn occurrence_date_rejects_invalid_day_month() {
        assert_eq!(occurrence_date(30, 2, 2028, Feb29Policy::Feb28), None);
        assert_eq!(occurrence_date(31, 4, 2027, Feb29Policy::Feb28), None);
        assert_eq!(occurrence_date(0, 1, 2027, Feb29Policy::Feb28), None);
        assert_eq!(occurrence_date(1, 13, 2027, Feb29Policy::Feb28), None);
        assert_eq!(
            occurrence_date(u8::MAX, u8::MAX, 2027, Feb29Policy::Mar1),
            None
        );
        assert_eq!(occurrence_date(1, 1, i32::MAX, Feb29Policy::Mar1), None);
    }

    #[test]
    fn feb29_observed_on_table() {
        use Feb29Policy::{Feb28, Mar1};
        assert!(feb29_observed_on(d(2027, 2, 28), Feb28));
        assert!(!feb29_observed_on(d(2027, 3, 1), Feb28));
        assert!(feb29_observed_on(d(2027, 3, 1), Mar1));
        assert!(!feb29_observed_on(d(2027, 2, 28), Mar1));
        // Leap year: no extra match on 28.02 or 01.03.
        assert!(!feb29_observed_on(d(2028, 2, 28), Feb28));
        assert!(!feb29_observed_on(d(2028, 3, 1), Mar1));
        assert!(!feb29_observed_on(d(2028, 2, 29), Feb28));
        assert!(feb29_observed_on(d(2100, 2, 28), Feb28));
        assert!(!feb29_observed_on(d(2000, 2, 28), Feb28));
    }

    /// The selection rule of the engine: records by the target's own
    /// day and month, plus 29.02 records when [`feb29_observed_on`].
    fn selected(record: DayMonth, target: NaiveDate, policy: Feb29Policy) -> bool {
        let own =
            u32::from(record.month()) == target.month() && u32::from(record.day()) == target.day();
        own || (record.is_feb29() && feb29_observed_on(target, policy))
    }

    fn fires_in_year(record: DayMonth, year: i32, policy: Feb29Policy) -> Vec<NaiveDate> {
        d(year, 1, 1)
            .iter_days()
            .take_while(|x| x.year() == year)
            .filter(|target| selected(record, *target, policy))
            .collect()
    }

    #[test]
    fn feb29_fires_once_per_year_2027_and_2028() {
        let feb29 = DayMonth::new(29, 2).unwrap();
        assert_eq!(
            fires_in_year(feb29, 2027, Feb29Policy::Feb28),
            vec![d(2027, 2, 28)]
        );
        assert_eq!(
            fires_in_year(feb29, 2027, Feb29Policy::Mar1),
            vec![d(2027, 3, 1)]
        );
        // 2028: only 29.02, no repeat on 28.02.
        assert_eq!(
            fires_in_year(feb29, 2028, Feb29Policy::Feb28),
            vec![d(2028, 2, 29)]
        );
        assert_eq!(
            fires_in_year(feb29, 2028, Feb29Policy::Mar1),
            vec![d(2028, 2, 29)]
        );
    }

    #[test]
    fn selection_agrees_with_occurrence_for_every_day() {
        for policy in [Feb29Policy::Feb28, Feb29Policy::Mar1] {
            for year in [2027, 2028, 2100] {
                for month in 1..=12u8 {
                    for day in 1..=31u8 {
                        let Ok(record) = DayMonth::new(u32::from(day), u32::from(month)) else {
                            continue;
                        };
                        let expected = occurrence_date(day, month, year, policy).unwrap();
                        assert_eq!(
                            fires_in_year(record, year, policy),
                            vec![expected],
                            "{day}.{month}.{year} {policy}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn target_date_offsets() {
        assert_eq!(target_date(d(2026, 11, 22), 0), Some(d(2026, 11, 22)));
        assert_eq!(target_date(d(2026, 12, 31), 1), Some(d(2027, 1, 1)));
        // Seven days before 01.03.2027 is 22.02.2027; 29.02 under mar1
        // is reminded then.
        let target = target_date(d(2027, 2, 22), 7).unwrap();
        assert_eq!(target, d(2027, 3, 1));
        assert!(feb29_observed_on(target, Feb29Policy::Mar1));
        // Three days before 29.02.2028.
        assert_eq!(target_date(d(2028, 2, 26), 3), Some(d(2028, 2, 29)));
        assert_eq!(target_date(NaiveDate::MAX, 1), None);
    }

    // ---- due_slots / plan_slots ----------------------------------------

    const MSK_10: u16 = 10 * 60;

    fn msk() -> Tz {
        tz("Europe/Moscow")
    }

    #[test]
    fn restart_before_slot_waits_then_fires_once() {
        let day = d(2026, 11, 22);
        let yesterday = d(2026, 11, 21);
        // Restart at 06:30 UTC: nothing yet.
        assert!(due_slots(utc(2026, 11, 22, 6, 30), msk(), MSK_10, Some(yesterday), 1).is_empty());
        assert!(due_slots(utc(2026, 11, 22, 6, 59), msk(), MSK_10, Some(yesterday), 1).is_empty());
        // 07:00 UTC: today is due.
        assert_eq!(
            due_slots(utc(2026, 11, 22, 7, 0), msk(), MSK_10, Some(yesterday), 1),
            vec![day]
        );
        // Restart at 07:05 after the slot was processed: nothing again.
        assert!(due_slots(utc(2026, 11, 22, 7, 5), msk(), MSK_10, Some(day), 1).is_empty());
    }

    #[test]
    fn downtime_over_slot_catches_up_at_start() {
        let plan = plan_slots(
            utc(2026, 11, 22, 8, 0),
            msk(),
            MSK_10,
            Some(d(2026, 11, 21)),
            1,
        );
        assert_eq!(plan.due, vec![d(2026, 11, 22)]);
        assert_eq!(plan.skipped_too_old, None);
        assert_eq!(plan.processed_through(), Some(d(2026, 11, 22)));
    }

    #[test]
    fn two_days_down_sends_only_yesterday() {
        // Last processed 19.11; down on 20.11 and 21.11; start on 22.11
        // before the slot.
        let plan = plan_slots(
            utc(2026, 11, 22, 6, 0),
            msk(),
            MSK_10,
            Some(d(2026, 11, 19)),
            1,
        );
        assert_eq!(plan.due, vec![d(2026, 11, 21)]);
        let skipped = plan.skipped_too_old.unwrap();
        assert_eq!(
            (skipped.first, skipped.last),
            (d(2026, 11, 20), d(2026, 11, 20))
        );
        assert_eq!(skipped.days(), 1);
        assert_eq!(plan.processed_through(), Some(d(2026, 11, 21)));

        // After today's slot both yesterday and today are due.
        let plan = plan_slots(
            utc(2026, 11, 22, 7, 0),
            msk(),
            MSK_10,
            Some(d(2026, 11, 19)),
            1,
        );
        assert_eq!(plan.due, vec![d(2026, 11, 21), d(2026, 11, 22)]);
        assert_eq!(plan.skipped_too_old.unwrap().days(), 1);
    }

    #[test]
    fn catch_up_window_sizes() {
        let now = utc(2026, 11, 22, 12, 0);
        let last = Some(d(2026, 11, 10));
        let plan = plan_slots(now, msk(), MSK_10, last, 0);
        assert_eq!(plan.due, vec![d(2026, 11, 22)]);
        assert_eq!(plan.skipped_too_old.unwrap().days(), 11);

        let plan = plan_slots(now, msk(), MSK_10, last, 3);
        assert_eq!(
            plan.due,
            vec![
                d(2026, 11, 19),
                d(2026, 11, 20),
                d(2026, 11, 21),
                d(2026, 11, 22)
            ]
        );
        let skipped = plan.skipped_too_old.unwrap();
        assert_eq!(
            (skipped.first, skipped.last),
            (d(2026, 11, 11), d(2026, 11, 18))
        );
        assert_eq!(skipped.days(), 8);
    }

    #[test]
    fn skipped_only_reported_until_processed_through() {
        let now = utc(2026, 11, 22, 6, 0);
        let first = plan_slots(now, msk(), MSK_10, Some(d(2026, 11, 15)), 0);
        assert!(first.due.is_empty());
        assert_eq!(first.skipped_too_old.unwrap().days(), 6);
        // The engine advances last_processed; the next tick reports nothing.
        let next = plan_slots(now, msk(), MSK_10, first.processed_through(), 0);
        assert!(next.is_empty());
        assert_eq!(next.processed_through(), None);
    }

    #[test]
    fn years_idle_is_a_range_not_a_list() {
        let plan = plan_slots(
            utc(2026, 11, 22, 12, 0),
            msk(),
            MSK_10,
            Some(d(2000, 1, 1)),
            1,
        );
        assert_eq!(plan.due, vec![d(2026, 11, 21), d(2026, 11, 22)]);
        let skipped = plan.skipped_too_old.unwrap();
        assert_eq!(skipped.first, d(2000, 1, 2));
        assert_eq!(skipped.last, d(2026, 11, 20));
        let expected = d(2026, 11, 20)
            .signed_duration_since(d(2000, 1, 2))
            .num_days()
            + 1;
        assert_eq!(skipped.days(), u64::try_from(expected).unwrap());
    }

    #[test]
    fn never_processed_starts_at_catch_up_window() {
        let now = utc(2026, 11, 22, 12, 0);
        let plan = plan_slots(now, msk(), MSK_10, None, 1);
        assert_eq!(plan.due, vec![d(2026, 11, 21), d(2026, 11, 22)]);
        assert_eq!(plan.skipped_too_old, None);
        assert_eq!(
            due_slots(now, msk(), MSK_10, None, 0),
            vec![d(2026, 11, 22)]
        );
        assert!(due_slots(utc(2026, 11, 22, 6, 0), msk(), MSK_10, None, 0).is_empty());
    }

    #[test]
    fn last_processed_in_future_gives_nothing() {
        let now = utc(2026, 11, 22, 12, 0);
        for last in [d(2026, 11, 22), d(2026, 11, 23), d(2027, 1, 1)] {
            let plan = plan_slots(now, msk(), MSK_10, Some(last), 3);
            assert!(plan.is_empty(), "{last}");
        }
        assert!(plan_slots(now, msk(), MSK_10, Some(NaiveDate::MAX), 3).is_empty());
    }

    #[test]
    fn vladivostok_due_at_2100_utc_previous_day() {
        let vl = tz("Asia/Vladivostok");
        let last = Some(d(2026, 11, 22));
        assert!(due_slots(utc(2026, 11, 22, 20, 59), vl, hm(7, 0), last, 1).is_empty());
        assert_eq!(
            due_slots(utc(2026, 11, 22, 21, 0), vl, hm(7, 0), last, 1),
            vec![d(2026, 11, 23)]
        );
    }

    #[test]
    fn berlin_gap_day_due_at_0300_local() {
        let berlin = tz("Europe/Berlin");
        let last = Some(d(2026, 3, 28));
        assert!(due_slots(utc(2026, 3, 29, 0, 59), berlin, hm(2, 30), last, 1).is_empty());
        assert_eq!(
            due_slots(utc(2026, 3, 29, 1, 0), berlin, hm(2, 30), last, 1),
            vec![d(2026, 3, 29)]
        );
    }

    #[test]
    fn fold_day_due_once_at_earlier_instant() {
        let berlin = tz("Europe/Berlin");
        let last = Some(d(2026, 10, 24));
        assert_eq!(
            due_slots(utc(2026, 10, 25, 0, 30), berlin, hm(2, 30), last, 1),
            vec![d(2026, 10, 25)]
        );
        // The second 02:30 (CET) does not make the date due again.
        assert!(due_slots(
            utc(2026, 10, 25, 1, 30),
            berlin,
            hm(2, 30),
            Some(d(2026, 10, 25)),
            1
        )
        .is_empty());
    }

    #[test]
    fn extreme_offsets_use_local_today() {
        // 22.11 10:30 UTC is already 23.11 00:30 in Kiritimati and still
        // 21.11 22:30 at UTC−12.
        let now = utc(2026, 11, 22, 10, 30);
        assert_eq!(
            due_slots(now, tz("Pacific/Kiritimati"), 0, Some(d(2026, 11, 22)), 1),
            vec![d(2026, 11, 23)]
        );
        assert_eq!(
            due_slots(now, tz("Etc/GMT+12"), hm(22, 0), Some(d(2026, 11, 20)), 1),
            vec![d(2026, 11, 21)]
        );
        assert!(due_slots(now, tz("Etc/GMT+12"), hm(23, 0), Some(d(2026, 11, 20)), 0).is_empty());
    }

    #[test]
    fn one_due_per_date_over_a_simulated_year() {
        // Tick every 5 minutes with a fake clock across a DST year; each local
        // date must become due exactly once, never before its slot.
        for (zone, minute) in [
            ("Europe/Berlin", hm(2, 30)),
            ("Australia/Lord_Howe", hm(2, 15)),
            ("Asia/Vladivostok", hm(7, 0)),
            ("Pacific/Kiritimati", 0),
        ] {
            let zone_tz = tz(zone);
            let mut last = Some(d(2025, 12, 31));
            let mut seen = Vec::new();
            let mut now = utc(2026, 1, 1, 0, 0);
            let end = utc(2027, 1, 1, 0, 0);
            while now < end {
                let plan = plan_slots(now, zone_tz, minute, last, 1);
                assert_eq!(plan.skipped_too_old, None, "{zone} {now}");
                for date in &plan.due {
                    assert!(slot_instant(*date, minute, zone_tz) <= now);
                    seen.push(*date);
                }
                if let Some(through) = plan.processed_through() {
                    last = Some(through);
                }
                now += TimeDelta::minutes(5);
            }
            // Exactly the dates whose slot is at or before the last tick, in
            // order, each once: no loss and no duplicate in any zone.
            let last_tick = end - TimeDelta::minutes(5);
            let expected: Vec<NaiveDate> = d(2026, 1, 1)
                .iter_days()
                .take_while(|date| slot_instant(*date, minute, zone_tz) <= last_tick)
                .collect();
            assert!(expected.len() >= 365, "{zone}: {}", expected.len());
            assert_eq!(seen, expected, "{zone}");
        }
    }

    // ---- resume rule ----------------------------------------------------

    #[test]
    fn resume_before_and_after_slot() {
        // Before today's slot → today − 1 (today is sent).
        assert_eq!(
            resume_last_processed(utc(2026, 11, 22, 6, 59), msk(), MSK_10),
            d(2026, 11, 21)
        );
        // At or after the slot → today (nothing is sent today).
        assert_eq!(
            resume_last_processed(utc(2026, 11, 22, 7, 0), msk(), MSK_10),
            d(2026, 11, 22)
        );
        // Resuming never back-fills: the plan right after resuming holds
        // at most today's slot.
        let now = utc(2026, 11, 22, 6, 0);
        let last = resume_last_processed(now, msk(), MSK_10);
        let plan = plan_slots(utc(2026, 11, 22, 7, 0), msk(), MSK_10, Some(last), 3);
        assert_eq!(plan.due, vec![d(2026, 11, 22)]);
        assert_eq!(plan.skipped_too_old, None);
    }
}
