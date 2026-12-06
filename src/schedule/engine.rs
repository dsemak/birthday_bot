//! Reminder engine: the scheduler tick that plans slots, creates deliveries
//! and sends them with retries.
//!
//! Every attempt ends as `sent`, `retry` or `failed`, panics included, and
//! one broken chat never stops the others. A retry skips the `parts_sent`
//! parts only when nothing could have changed the render since the delivery
//! was created; otherwise the whole message is resent (at-least-once).

use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, NaiveDate, TimeDelta, Utc};
use futures_util::FutureExt;
use teloxide::types::ChatId;
use thiserror::Error;
use tokio::time::MissedTickBehavior;

use super::message::{self, ReminderItem};
use super::{feb29_observed_on, occurrence_date, plan_slots, slot_instant, target_date};
use crate::config::{SchedulerConfig, SchedulerMode};
use crate::domain::age_on;
use crate::error::AppError;
use crate::handlers::{members, Deps};
use crate::ops::health::ProcessMetrics;
use crate::services::settings::parse_stored_template;
use crate::storage::birthdays::{Birthday, BirthdayStatus};
use crate::storage::chats::{Chat, ChatStatus};
use crate::storage::deliveries::{CreateOutcome, Delivery, DeliveryStatus, NewItem};
use crate::storage::meta::MetaKey;
use crate::storage::{
    unix_ts, BirthdayRepository, ChangeLogRepository, ChatRepository, DeliveryRepository,
    MetaRepository, Storage, StorageError, Transaction,
};
use crate::telegram::{ApiError, ErrorKind, SendOptions};

/// Chats read per page (keyset pagination by `chat_id`).
const CHAT_PAGE: u32 = 500;

/// Pending deliveries claimed per tick; the rest waits for the next tick.
const PENDING_BATCH: u32 = 500;

/// Failed attempts after which a rate-limited delivery is `failed`.
const RATE_LIMIT_MAX_ATTEMPTS: u32 = 5;

/// Failed attempts after which a transiently failing delivery is `failed`.
const TRANSIENT_MAX_ATTEMPTS: u32 = 6;

/// First transient backoff step.
const BACKOFF_BASE: TimeDelta = TimeDelta::seconds(30);

/// Upper bound of the transient backoff.
const BACKOFF_MAX: TimeDelta = TimeDelta::minutes(30);

/// Largest random delay added to a retry, so chats limited together do not
/// come back in one burst.
const JITTER_MAX_SECONDS: i64 = 5;

/// `last_error` of a rate-limited attempt.
const CODE_RATE_LIMITED: &str = "rate_limited";
/// `last_error` of a chat the bot can no longer write to.
const CODE_CHAT_GONE: &str = "chat_gone";
/// `last_error` of a network, timeout or server failure.
const CODE_TRANSIENT: &str = "transient";
/// `last_error` of a request Telegram rejects for good (a bug).
const CODE_PERMANENT: &str = "permanent";
/// `last_error` of an attempt that panicked.
const CODE_PANIC: &str = "panic";
/// `last_error` of an internal (storage) error.
const CODE_INTERNAL: &str = "internal";
/// `last_error` of a second `MigrateToChatId` in one attempt.
const CODE_MIGRATED: &str = "migrated";

/// Engine error outside a single chat (a broken database).
#[derive(Debug, Error)]
pub enum EngineError {
    /// Storage operation failed.
    #[error("scheduler storage error")]
    Storage(#[source] StorageError),
    /// Moving a migrated group to its new chat id failed.
    #[error("chat migration failed")]
    Migration(#[source] AppError),
}

impl EngineError {
    /// Stable code for the `error_code` log field.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Storage(error) => error.context(),
            Self::Migration(_) => "scheduler.migrate_chat",
        }
    }
}

/// Counters of one tick, logged as `tick_done`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TickReport {
    /// Chats with reminders on that were looked at.
    pub chats: u64,
    /// Deliveries created for new slots.
    pub created: u64,
    /// Deliveries closed as `sent`.
    pub sent: u64,
    /// Attempts that ended in `retry`.
    pub retried: u64,
    /// Deliveries closed as `failed`, chat gone included.
    pub failed: u64,
    /// Chats marked `bot_removed` by a delivery error.
    pub chats_gone: u64,
    /// Dates skipped as older than `catch_up_days`.
    pub skipped_too_old: u64,
    /// Chats whose processing failed.
    pub chat_errors: u64,
    /// Caught panics.
    pub panics: u64,
}

/// How an attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Closed {
    /// Delivered, or nothing was left to deliver.
    Sent,
    /// Closed without a Bot API call: reminders were turned off.
    Dropped,
    /// Left in `retry`.
    Retry,
    /// Closed as `failed`.
    Failed,
    /// Closed as `failed` and the chat marked `bot_removed`.
    ChatGone,
}

/// The scheduler engine; shares [`Deps`] (and so the `/status` counters and
/// role cache) with the handlers.
#[derive(Debug, Clone)]
pub struct Engine<S> {
    deps: Deps<S>,
    mode: SchedulerMode,
    catch_up_days: u8,
    tick_period: Duration,
}

impl<S: Storage> Engine<S> {
    /// Creates the engine from the handler dependencies and `[scheduler]`.
    pub fn new(deps: Deps<S>, config: &SchedulerConfig) -> Self {
        Self {
            deps,
            mode: config.mode,
            catch_up_days: config.catch_up_days,
            tick_period: Duration::from_secs(u64::from(config.tick_seconds.max(1))),
        }
    }

    fn metrics(&self) -> &Arc<ProcessMetrics> {
        &self.deps.maintainer.metrics
    }

    fn is_live(&self) -> bool {
        self.mode == SchedulerMode::Live
    }

    /// Runs [`Engine::recover`], then ticks right away and every
    /// `tick_seconds` until `shutdown` resolves; returns at once in mode `off`.
    ///
    /// Shutdown is cooperative: no new retry, chat or slot is claimed, but an
    /// attempt already started is finished and recorded, so a planned stop
    /// never leaves a sent message unrecorded.
    ///
    /// # Errors
    ///
    /// Only [`Engine::recover`] failing at start.
    pub async fn run<F>(&self, shutdown: F) -> Result<(), EngineError>
    where
        F: Future<Output = ()>,
    {
        if self.mode == SchedulerMode::Off {
            tracing::info!(event = "scheduler_off", "scheduler is off");
            return Ok(());
        }
        self.recover().await?;
        tracing::info!(
            event = "scheduler_started",
            dry_run = !self.is_live(),
            tick_seconds = self.tick_period.as_secs(),
            catch_up_days = self.catch_up_days,
            "scheduler started"
        );
        let mut interval = tokio::time::interval(self.tick_period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut shutdown = std::pin::pin!(shutdown);
        let stop = AtomicBool::new(false);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                _ = interval.tick() => {}
            }
            let now = self.deps.clock.now_utc();
            let mut tick = std::pin::pin!(self.tick_until(now, &stop));
            let stopping = tokio::select! {
                result = &mut tick => {
                    log_tick_result(result);
                    false
                }
                () = &mut shutdown => true,
            };
            if stopping {
                stop.store(true, Ordering::SeqCst);
                tracing::info!(
                    event = "scheduler_stopping",
                    "finishing the attempt in progress"
                );
                log_tick_result(tick.await);
                break;
            }
        }
        tracing::info!(event = "scheduler_stopped", "scheduler stopped");
        Ok(())
    }

    /// Moves deliveries left in `sending` by a crash to `retry`, due now, so
    /// they do not wait for their lease to expire.
    ///
    /// # Errors
    ///
    /// A storage error.
    pub async fn recover(&self) -> Result<u64, EngineError> {
        let now = self.deps.clock.now_utc();
        let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
        let moved = tx
            .recover_sending_deliveries(now)
            .await
            .map_err(EngineError::Storage)?;
        Transaction::commit(tx)
            .await
            .map_err(EngineError::Storage)?;
        if moved > 0 {
            tracing::warn!(
                event = "deliveries_recovered",
                count = moved,
                "interrupted deliveries will be retried"
            );
        }
        Ok(moved)
    }

    /// [`Engine::tick_until`] that is never stopped.
    #[cfg(test)]
    pub async fn tick(&self, now: DateTime<Utc>) -> Result<TickReport, EngineError> {
        self.tick_until(now, &AtomicBool::new(false)).await
    }

    /// Runs one tick at `now`; once `stop` is set nothing new is claimed.
    /// Errors of a single chat or delivery are logged and counted, never
    /// returned.
    ///
    /// # Errors
    ///
    /// A storage error outside any chat.
    async fn tick_until(
        &self,
        now: DateTime<Utc>,
        stop: &AtomicBool,
    ) -> Result<TickReport, EngineError> {
        let mut report = TickReport::default();
        if self.mode == SchedulerMode::Off {
            return Ok(report);
        }
        let started = Instant::now();
        {
            let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
            tx.set_meta_time(MetaKey::LastTickAt, now)
                .await
                .map_err(EngineError::Storage)?;
            Transaction::commit(tx)
                .await
                .map_err(EngineError::Storage)?;
        }
        self.retry_pending(now, stop, &mut report).await?;
        self.process_chats(now, stop, &mut report).await?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            event = "tick_done",
            duration_ms,
            chats = report.chats,
            created = report.created,
            sent = report.sent,
            retried = report.retried,
            failed = report.failed,
            chat_errors = report.chat_errors,
            panics = report.panics,
            "scheduler tick done"
        );
        Ok(report)
    }

    /// Claims and sends due retries.
    async fn retry_pending(
        &self,
        now: DateTime<Utc>,
        stop: &AtomicBool,
        report: &mut TickReport,
    ) -> Result<(), EngineError> {
        let pending = {
            let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
            conn.list_pending_deliveries(now, PENDING_BATCH)
                .await
                .map_err(EngineError::Storage)?
        };
        for candidate in pending {
            if is_stopping(stop) {
                return Ok(());
            }
            let claimed = match self.claim_delivery(candidate.id, now).await {
                Ok(claimed) => claimed,
                Err(EngineError::Storage(StorageError::NotFound)) => continue,
                Err(error) => {
                    tracing::warn!(
                        event = "delivery_claim_failed",
                        delivery_id = candidate.id,
                        error_code = error.code(),
                        "delivery claim failed"
                    );
                    continue;
                }
            };
            self.deliver(claimed, now, report).await;
        }
        Ok(())
    }

    async fn claim_delivery(&self, id: i64, now: DateTime<Utc>) -> Result<Delivery, EngineError> {
        let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
        let delivery = tx
            .start_delivery_attempt(id, now)
            .await
            .map_err(EngineError::Storage)?;
        Transaction::commit(tx)
            .await
            .map_err(EngineError::Storage)?;
        Ok(delivery)
    }

    /// Walks the active chats, each isolated from the others.
    async fn process_chats(
        &self,
        now: DateTime<Utc>,
        stop: &AtomicBool,
        report: &mut TickReport,
    ) -> Result<(), EngineError> {
        let mut after = None;
        loop {
            if is_stopping(stop) {
                return Ok(());
            }
            let page = {
                let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
                conn.list_active_enabled_chats(after, CHAT_PAGE)
                    .await
                    .map_err(EngineError::Storage)?
            };
            let full = u32::try_from(page.len()).is_ok_and(|len| len >= CHAT_PAGE);
            for chat in page {
                if is_stopping(stop) {
                    return Ok(());
                }
                after = Some(chat.chat_id);
                report.chats += 1;
                let chat_id = chat.chat_id;
                // Built inside the guard, so a panic while creating it is caught too.
                let outcome =
                    AssertUnwindSafe(async { self.process_chat(chat, now, stop, report).await })
                        .catch_unwind()
                        .await;
                match outcome {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        report.chat_errors += 1;
                        tracing::warn!(
                            event = "chat_tick_error",
                            chat_id,
                            error_code = error.code(),
                            "chat skipped in this tick"
                        );
                    }
                    Err(_payload) => {
                        // The payload is dropped unread: it may contain personal data.
                        self.record_panic(chat_id, None, report);
                    }
                }
            }
            if !full {
                return Ok(());
            }
        }
    }

    fn record_panic(&self, chat_id: i64, delivery_id: Option<i64>, report: &mut TickReport) {
        report.panics += 1;
        self.metrics().record_chat_tick_panic();
        tracing::error!(
            event = "chat_tick_panic",
            chat_id,
            delivery_id,
            "panic while processing a chat"
        );
    }

    /// Plans, records and sends the due slots of one chat.
    async fn process_chat(
        &self,
        chat: Chat,
        now: DateTime<Utc>,
        stop: &AtomicBool,
        report: &mut TickReport,
    ) -> Result<(), EngineError> {
        let plan = plan_slots(
            now,
            chat.timezone,
            chat.notify_minute,
            chat.last_processed_date,
            self.catch_up_days,
        );
        if plan.is_empty() {
            return Ok(());
        }
        // Counted only after `last_processed_date` moved past the range, so a
        // chat planned again does not count the same dates twice.
        let mut pending_skip = plan.skipped_too_old.map(|range| range.days());
        let offsets = {
            let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
            conn.get_chat_notify_offsets(chat.chat_id)
                .await
                .map_err(EngineError::Storage)?
        };
        let mut expected_last = chat.last_processed_date;

        if plan.due.is_empty() {
            if let Some(through) = plan.processed_through() {
                let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
                if !self
                    .is_chat_unchanged(&mut tx, &chat, expected_last)
                    .await?
                {
                    return Ok(());
                }
                tx.set_chat_last_processed_date(chat.chat_id, through)
                    .await
                    .map_err(EngineError::Storage)?;
                Transaction::commit(tx)
                    .await
                    .map_err(EngineError::Storage)?;
                self.count_skipped(chat.chat_id, pending_skip.take(), report);
            }
            return Ok(());
        }

        for slot_date in plan.due.iter().copied() {
            if is_stopping(stop) {
                // `last_processed_date` points at the last recorded slot.
                return Ok(());
            }
            let due_at = slot_instant(slot_date, chat.notify_minute, chat.timezone);
            let items = self
                .collect_items(&chat, slot_date, due_at, &offsets)
                .await?;
            let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
            if !self
                .is_chat_unchanged(&mut tx, &chat, expected_last)
                .await?
            {
                return Ok(());
            }
            let outcome = tx
                .create_sending_delivery(chat.chat_id, slot_date, due_at, &items, now)
                .await
                .map_err(EngineError::Storage)?;
            tx.set_chat_last_processed_date(chat.chat_id, slot_date)
                .await
                .map_err(EngineError::Storage)?;
            Transaction::commit(tx)
                .await
                .map_err(EngineError::Storage)?;
            expected_last = Some(slot_date);
            self.count_skipped(chat.chat_id, pending_skip.take(), report);

            if let CreateOutcome::Created { delivery_id, .. } = outcome {
                report.created += 1;
                let delivery = {
                    let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
                    conn.get_delivery(delivery_id)
                        .await
                        .map_err(EngineError::Storage)?
                };
                match delivery {
                    Some(delivery) => self.deliver(delivery, now, report).await,
                    None => tracing::warn!(
                        event = "delivery_vanished",
                        chat_id = chat.chat_id,
                        delivery_id,
                        "created delivery not found"
                    ),
                }
            }
        }
        Ok(())
    }

    /// Counts and logs skipped dates after `last_processed_date` moved past
    /// them.
    fn count_skipped(&self, chat_id: i64, days: Option<u64>, report: &mut TickReport) {
        let Some(days) = days else {
            return;
        };
        report.skipped_too_old = report.skipped_too_old.saturating_add(days);
        self.metrics().record_skipped_too_old(days);
        tracing::warn!(
            event = "skipped_too_old",
            chat_id,
            count = days,
            "slots older than catch_up_days skipped"
        );
    }

    /// Re-reads the chat in the writing transaction: `false` if a handler
    /// changed what the plan was based on.
    async fn is_chat_unchanged(
        &self,
        conn: &mut impl ChatRepository,
        listed: &Chat,
        expected_last: Option<NaiveDate>,
    ) -> Result<bool, EngineError> {
        let fresh = conn
            .get_chat(listed.chat_id)
            .await
            .map_err(EngineError::Storage)?;
        let same = fresh.is_some_and(|fresh| {
            fresh.status == ChatStatus::Active
                && fresh.is_notifications_on()
                && fresh.timezone == listed.timezone
                && fresh.notify_minute == listed.notify_minute
                && fresh.feb29_policy == listed.feb29_policy
                && fresh.last_processed_date == expected_last
        });
        if !same {
            tracing::debug!(event = "chat_changed_during_tick", chat_id = listed.chat_id);
        }
        Ok(same)
    }

    /// Items of one slot: `ok` records observed on `slot_date + k`, set no later
    /// than the slot and not yet taken.
    async fn collect_items(
        &self,
        chat: &Chat,
        slot_date: NaiveDate,
        due_at: DateTime<Utc>,
        offsets: &[u8],
    ) -> Result<Vec<NewItem>, EngineError> {
        let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
        let slot_ts = unix_ts(due_at);
        let mut items = Vec::new();
        for &days_before in offsets {
            let Some(target) = target_date(slot_date, days_before) else {
                continue;
            };
            let (Ok(month), Ok(day)) = (u8::try_from(target.month()), u8::try_from(target.day()))
            else {
                continue;
            };
            let mut records = conn
                .list_birthdays_due_on(chat.chat_id, month, day)
                .await
                .map_err(EngineError::Storage)?;
            if feb29_observed_on(target, chat.feb29_policy) {
                records.extend(
                    conn.list_feb29_birthdays(chat.chat_id)
                        .await
                        .map_err(EngineError::Storage)?,
                );
            }
            if records.is_empty() {
                continue;
            }
            let taken = conn
                .list_taken_birthday_ids(chat.chat_id, target, days_before)
                .await
                .map_err(EngineError::Storage)?;
            for record in records {
                if record.status != BirthdayStatus::Ok || record.date_set_at > slot_ts {
                    // needs_review is never sent: its data is not trusted. A date set after
                    // the slot waits for the next year.
                    continue;
                }
                if taken.binary_search(&record.id).is_ok() {
                    continue;
                }
                let occurrence = match (record.day, record.month) {
                    (Some(day), Some(month)) => {
                        occurrence_date(day, month, target.year(), chat.feb29_policy)
                    }
                    _ => None,
                };
                if occurrence != Some(target) {
                    tracing::warn!(
                        event = "record_date_corrupt",
                        chat_id = chat.chat_id,
                        record_id = record.id,
                        "record skipped: stored date is not valid"
                    );
                    continue;
                }
                items.push(NewItem {
                    birthday_id: record.id,
                    occurrence_date: target,
                    days_before,
                });
            }
        }
        Ok(items)
    }

    /// Sends a claimed delivery and always closes the attempt.
    async fn deliver(&self, delivery: Delivery, now: DateTime<Utc>, report: &mut TickReport) {
        let id = delivery.id;
        let chat_id = delivery.chat_id;
        let attempts = delivery.attempts;
        let outcome = AssertUnwindSafe(async { self.run_attempt(delivery, now).await })
            .catch_unwind()
            .await;
        let closed = match outcome {
            Ok(Ok(closed)) => Some(closed),
            Ok(Err(error)) => {
                tracing::warn!(
                    event = "delivery_error",
                    chat_id,
                    delivery_id = id,
                    error_code = error.code(),
                    "delivery attempt failed internally"
                );
                self.close_transient(id, chat_id, attempts, CODE_INTERNAL, now)
                    .await
            }
            Err(_payload) => {
                self.record_panic(chat_id, Some(id), report);
                self.close_transient(id, chat_id, attempts, CODE_PANIC, now)
                    .await
            }
        };
        match closed {
            Some(Closed::Sent) => report.sent += 1,
            Some(Closed::Dropped) | None => {}
            Some(Closed::Retry) => report.retried += 1,
            Some(Closed::Failed) => report.failed += 1,
            Some(Closed::ChatGone) => {
                report.failed += 1;
                report.chats_gone += 1;
            }
        }
    }

    /// Closes an unclassified failure (panic, internal error) with the
    /// transient policy; if that fails, the lease brings the delivery back.
    async fn close_transient(
        &self,
        id: i64,
        chat_id: i64,
        attempts: u32,
        code: &'static str,
        now: DateTime<Utc>,
    ) -> Option<Closed> {
        match self
            .close_with_policy(id, chat_id, attempts, ErrorKind::Transient, code, now)
            .await
        {
            Ok(closed) => Some(closed),
            Err(error) => {
                tracing::warn!(
                    event = "delivery_close_failed",
                    chat_id,
                    delivery_id = id,
                    error_code = error.code(),
                    "attempt not closed, the lease will expire"
                );
                None
            }
        }
    }

    /// One attempt: render, send the missing parts, close.
    async fn run_attempt(
        &self,
        delivery: Delivery,
        now: DateTime<Utc>,
    ) -> Result<Closed, EngineError> {
        let mut delivery = delivery;
        let mut migrated = false;
        'attempt: loop {
            let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
            let chat = conn
                .get_chat(delivery.chat_id)
                .await
                .map_err(EngineError::Storage)?;
            let chat = match chat {
                Some(chat) if chat.status == ChatStatus::Active => chat,
                other => {
                    if other.is_some_and(|chat| chat.status == ChatStatus::Migrated) {
                        // A handler may have migrated the chat after the delivery was read.
                        let fresh = conn
                            .get_delivery(delivery.id)
                            .await
                            .map_err(EngineError::Storage)?;
                        if let Some(fresh) = fresh.filter(|fresh| {
                            fresh.chat_id != delivery.chat_id
                                && fresh.status == DeliveryStatus::Sending
                        }) {
                            drop(conn);
                            if migrated {
                                return self
                                    .close_with_policy(
                                        fresh.id,
                                        fresh.chat_id,
                                        fresh.attempts,
                                        ErrorKind::Transient,
                                        CODE_MIGRATED,
                                        now,
                                    )
                                    .await;
                            }
                            migrated = true;
                            delivery = fresh;
                            continue 'attempt;
                        }
                    }
                    drop(conn);
                    self.fail_delivery(&delivery, CODE_CHAT_GONE, "chat_inactive", now)
                        .await?;
                    return Ok(Closed::Failed);
                }
            };
            if !chat.is_notifications_on() {
                // Reminders were turned off meanwhile: close without a Bot API call, not
                // as `failed`, which would alert the maintainers.
                drop(conn);
                self.mark_sent(&delivery, now, false).await?;
                tracing::info!(
                    event = "delivery_dropped_notifications_off",
                    chat_id = delivery.chat_id,
                    delivery_id = delivery.id,
                    "reminders are off, delivery closed unsent"
                );
                return Ok(Closed::Dropped);
            }
            let items = conn
                .list_delivery_items(delivery.id)
                .await
                .map_err(EngineError::Storage)?;
            let mut records: Vec<Birthday> = Vec::with_capacity(items.len());
            let mut occurrences = Vec::with_capacity(items.len());
            for item in &items {
                if let Some(record) = conn
                    .get_birthday(delivery.chat_id, item.birthday_id)
                    .await
                    .map_err(EngineError::Storage)?
                {
                    if record.status == BirthdayStatus::Ok {
                        records.push(record);
                        occurrences.push(item.occurrence_date);
                    }
                }
            }
            let complete = records.len() == items.len();
            let resume = !migrated
                && (delivery.parts_sent == 0
                    || (complete
                        && is_render_unchanged_since(
                            &mut conn,
                            &chat,
                            &records,
                            delivery.created_at,
                        )
                        .await?));
            drop(conn);

            let created_at =
                DateTime::from_timestamp(delivery.created_at, 0).unwrap_or(DateTime::UNIX_EPOCH);
            let reference = message::reference_date(created_at, chat.timezone);
            let reminder_items: Vec<ReminderItem<'_>> = records
                .iter()
                .zip(occurrences.iter())
                .map(|(record, occurrence)| ReminderItem {
                    name: record.name.as_str(),
                    username: record.username.as_ref().map(|name| name.as_str()),
                    occurrence: *occurrence,
                    // From the occurrence, so every attempt renders the same age.
                    age: record.year.and_then(|year| age_on(year, *occurrence)),
                })
                .collect();
            // An invalid stored template falls back to the standard text.
            let template = chat
                .template
                .as_deref()
                .and_then(|text| parse_stored_template(chat.chat_id, text));
            let (parts, outcome) = message::reminder_parts_outcome(
                chat.language,
                reference,
                &reminder_items,
                template.as_ref(),
            );
            if outcome == message::TemplateOutcome::TooLarge {
                tracing::warn!(
                    event = "template_too_large",
                    chat_id = chat.chat_id,
                    "chat template exceeds the size budget, standard text used"
                );
            }
            if parts.is_empty() {
                // Every record was deleted (or needs review) since the delivery was
                // created.
                self.mark_sent(&delivery, now, false).await?;
                tracing::info!(
                    event = "delivery_empty",
                    chat_id = delivery.chat_id,
                    delivery_id = delivery.id,
                    "delivery has no records left"
                );
                return Ok(Closed::Sent);
            }
            let start = if resume {
                usize::try_from(delivery.parts_sent).unwrap_or(usize::MAX)
            } else {
                tracing::info!(
                    event = "delivery_resend_all",
                    chat_id = delivery.chat_id,
                    delivery_id = delivery.id,
                    parts_sent = delivery.parts_sent,
                    "content may have changed, the whole message is sent again"
                );
                0
            };
            let mut recorded = delivery.parts_sent;
            for (index, part) in parts.iter().enumerate().skip(start) {
                if self.is_live() {
                    let sent = self
                        .deps
                        .telegram
                        .send_text(ChatId(delivery.chat_id), part, SendOptions::new())
                        .await;
                    if let Err(error) = sent {
                        if let ErrorKind::Migrated(new_chat) = error.kind() {
                            if !migrated {
                                migrated = true;
                                if let Some(moved) = self.migrate(&delivery, new_chat).await? {
                                    delivery = moved;
                                    continue 'attempt;
                                }
                            }
                        }
                        return self.handle_error(&delivery, error, now).await;
                    }
                }
                let index = u32::try_from(index).unwrap_or(u32::MAX);
                if index == recorded {
                    let at = self.deps.clock.now_utc().max(now);
                    let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
                    tx.record_delivery_part_sent(delivery.id, index, at)
                        .await
                        .map_err(EngineError::Storage)?;
                    Transaction::commit(tx)
                        .await
                        .map_err(EngineError::Storage)?;
                    recorded = recorded.saturating_add(1);
                }
            }
            self.mark_sent(&delivery, now, true).await?;
            return Ok(Closed::Sent);
        }
    }

    /// Moves the chat after `MigrateToChatId`; returns the delivery rebound to
    /// the new id, or `None` if it was not moved.
    async fn migrate(
        &self,
        delivery: &Delivery,
        new_chat: ChatId,
    ) -> Result<Option<Delivery>, EngineError> {
        members::migrate_chat_ids(&self.deps, ChatId(delivery.chat_id), new_chat)
            .await
            .map_err(EngineError::Migration)?;
        let mut conn = self.deps.db.session().await.map_err(EngineError::Storage)?;
        let moved = conn
            .get_delivery(delivery.id)
            .await
            .map_err(EngineError::Storage)?;
        Ok(moved.filter(|moved| moved.chat_id == new_chat.0 && moved.chat_id != delivery.chat_id))
    }

    /// Closes the delivery as `sent` and logs the lag.
    async fn mark_sent(
        &self,
        delivery: &Delivery,
        now: DateTime<Utc>,
        delivered: bool,
    ) -> Result<(), EngineError> {
        let at = self.deps.clock.now_utc().max(now);
        let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
        tx.mark_delivery_sent(delivery.id, at)
            .await
            .map_err(EngineError::Storage)?;
        if delivered {
            tx.set_meta_time(MetaKey::LastSuccessfulDeliveryAt, at)
                .await
                .map_err(EngineError::Storage)?;
        }
        Transaction::commit(tx)
            .await
            .map_err(EngineError::Storage)?;
        if delivered {
            let lag_s = unix_ts(at).saturating_sub(delivery.due_at);
            tracing::info!(
                event = "delivery_sent",
                chat_id = delivery.chat_id,
                delivery_id = delivery.id,
                lag_s,
                dry_run = !self.is_live(),
                "reminder delivered"
            );
        }
        Ok(())
    }

    /// Applies the retry policy to a Bot API error.
    async fn handle_error(
        &self,
        delivery: &Delivery,
        error: ApiError,
        now: DateTime<Utc>,
    ) -> Result<Closed, EngineError> {
        match error.kind() {
            ErrorKind::ChatGone(reason) => {
                let at = self.deps.clock.now_utc().max(now);
                let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
                tx.set_chat_status(
                    delivery.chat_id,
                    ChatStatus::BotRemoved,
                    Some(reason.as_str()),
                    None,
                    at,
                )
                .await
                .map_err(EngineError::Storage)?;
                tx.mark_delivery_failed(delivery.id, CODE_CHAT_GONE, at)
                    .await
                    .map_err(EngineError::Storage)?;
                Transaction::commit(tx)
                    .await
                    .map_err(EngineError::Storage)?;
                tracing::warn!(
                    event = "chat_gone",
                    chat_id = delivery.chat_id,
                    delivery_id = delivery.id,
                    reason = reason.as_str(),
                    "bot can no longer write to the chat, reminders stopped"
                );
                Ok(Closed::ChatGone)
            }
            ErrorKind::Permanent => {
                self.fail_delivery(delivery, CODE_PERMANENT, error.code(), now)
                    .await?;
                Ok(Closed::Failed)
            }
            ErrorKind::RetryAfter(_) => {
                self.close_with_policy(
                    delivery.id,
                    delivery.chat_id,
                    delivery.attempts,
                    error.kind(),
                    CODE_RATE_LIMITED,
                    now,
                )
                .await
            }
            ErrorKind::Migrated(_) => {
                self.close_with_policy(
                    delivery.id,
                    delivery.chat_id,
                    delivery.attempts,
                    ErrorKind::Transient,
                    CODE_MIGRATED,
                    now,
                )
                .await
            }
            ErrorKind::Transient => {
                self.close_with_policy(
                    delivery.id,
                    delivery.chat_id,
                    delivery.attempts,
                    error.kind(),
                    CODE_TRANSIENT,
                    now,
                )
                .await
            }
        }
    }

    /// `failed(code)` right away; `api_code` goes only to the log.
    async fn fail_delivery(
        &self,
        delivery: &Delivery,
        code: &'static str,
        api_code: &'static str,
        now: DateTime<Utc>,
    ) -> Result<(), EngineError> {
        let at = self.deps.clock.now_utc().max(now);
        let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
        tx.mark_delivery_failed(delivery.id, code, at)
            .await
            .map_err(EngineError::Storage)?;
        Transaction::commit(tx)
            .await
            .map_err(EngineError::Storage)?;
        tracing::error!(
            event = "delivery_failed",
            chat_id = delivery.chat_id,
            delivery_id = delivery.id,
            error_code = code,
            api_code,
            "delivery failed"
        );
        Ok(())
    }

    /// `retry` with the delay of `kind`, or `failed(code)` once its attempt
    /// limit is reached; `attempts` counts earlier failures.
    async fn close_with_policy(
        &self,
        id: i64,
        chat_id: i64,
        attempts: u32,
        kind: ErrorKind,
        code: &'static str,
        now: DateTime<Utc>,
    ) -> Result<Closed, EngineError> {
        let at = self.deps.clock.now_utc().max(now);
        let total = attempts.saturating_add(1);
        let (limit, delay) = match kind {
            ErrorKind::RetryAfter(wait) => (
                RATE_LIMIT_MAX_ATTEMPTS,
                TimeDelta::from_std(wait).unwrap_or(BACKOFF_MAX),
            ),
            _ => (TRANSIENT_MAX_ATTEMPTS, compute_backoff(attempts)),
        };
        let mut tx = self.deps.db.begin().await.map_err(EngineError::Storage)?;
        if total >= limit {
            tx.mark_delivery_failed(id, code, at)
                .await
                .map_err(EngineError::Storage)?;
            Transaction::commit(tx)
                .await
                .map_err(EngineError::Storage)?;
            tracing::error!(
                event = "delivery_failed",
                chat_id,
                delivery_id = id,
                error_code = code,
                attempts = total,
                "delivery failed after the last attempt"
            );
            return Ok(Closed::Failed);
        }
        let jitter = TimeDelta::seconds(rand::random_range(0..=JITTER_MAX_SECONDS));
        let next = at + delay + jitter;
        tx.mark_delivery_retry(id, next, code, at)
            .await
            .map_err(EngineError::Storage)?;
        Transaction::commit(tx)
            .await
            .map_err(EngineError::Storage)?;
        tracing::warn!(
            event = "delivery_retry",
            chat_id,
            delivery_id = id,
            error_code = code,
            attempts = total,
            delay_s = (next - at).num_seconds(),
            "delivery will be retried"
        );
        Ok(Closed::Retry)
    }
}

fn is_stopping(stop: &AtomicBool) -> bool {
    stop.load(Ordering::SeqCst)
}

/// Logs a tick that failed as a whole.
fn log_tick_result(result: Result<TickReport, EngineError>) {
    if let Err(error) = result {
        tracing::error!(
            event = "tick_failed",
            error_code = error.code(),
            "scheduler tick failed"
        );
    }
}

/// Transient backoff: 30 s·2^attempts, at most 30 min.
fn compute_backoff(attempts: u32) -> TimeDelta {
    let factor = 1_i32.checked_shl(attempts.min(16)).unwrap_or(i32::MAX);
    BACKOFF_BASE
        .checked_mul(factor)
        .map_or(BACKOFF_MAX, |delay| delay.min(BACKOFF_MAX))
}

/// Whether nothing that shapes the render changed since the delivery was
/// created: chat settings, its journal and the items' records.
async fn is_render_unchanged_since(
    conn: &mut impl ChangeLogRepository,
    chat: &Chat,
    records: &[Birthday],
    created_at: i64,
) -> Result<bool, EngineError> {
    if chat.updated_at >= created_at || records.iter().any(|r| r.updated_at >= created_at) {
        return Ok(false);
    }
    let latest = conn
        .list_changes_for_chat(chat.chat_id, 1)
        .await
        .map_err(EngineError::Storage)?;
    Ok(latest.first().is_none_or(|entry| entry.ts < created_at))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::TimeZone;
    use chrono_tz::Tz;
    use teloxide::types::{
        BotCommand, BotCommandScope, CallbackQueryId, FileId, MessageId, UserId,
    };

    use super::*;
    use crate::clock::FakeClock;
    use crate::domain::{BirthdaySource, DayMonth, Feb29Policy, PersonName};
    use crate::i18n::Lang;
    use crate::storage::birthdays::{BirthdayEdit, NewBirthday};
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::deliveries::DeliveryStatus;
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::fake::Method;
    use crate::telegram::format::Html;
    use crate::telegram::{
        api::ApiFuture, api::FileInfo, ChatGoneReason, FakeTelegram, InlineKeyboard, MemberStatus,
        TelegramApi, MAX_MESSAGE_UTF16,
    };

    const MOSCOW: Tz = chrono_tz::Europe::Moscow;
    const VLADIVOSTOK: Tz = chrono_tz::Asia::Vladivostok;
    const BERLIN: Tz = chrono_tz::Europe::Berlin;

    /// What [`Wrapped`] does on `send_text` to its chat.
    #[derive(Debug)]
    enum Behavior {
        /// Panics.
        Panic,
        /// Signals `started`, waits `wait`, then sends.
        Delay {
            started: Arc<tokio::sync::Notify>,
            wait: Duration,
        },
    }

    /// FakeTelegram with a special behaviour on `send_text` to one chat.
    #[derive(Debug)]
    struct Wrapped {
        inner: Arc<FakeTelegram>,
        chat: ChatId,
        behavior: Behavior,
    }

    impl TelegramApi for Wrapped {
        fn send_text<'a>(
            &'a self,
            chat: ChatId,
            text: &'a Html,
            options: SendOptions,
        ) -> ApiFuture<'a, MessageId> {
            if chat != self.chat {
                return self.inner.send_text(chat, text, options);
            }
            match &self.behavior {
                Behavior::Panic => panic!("synthetic panic"),
                Behavior::Delay { started, wait } => {
                    let started = started.clone();
                    let wait = *wait;
                    Box::pin(async move {
                        started.notify_one();
                        tokio::time::sleep(wait).await;
                        self.inner.send_text(chat, text, options).await
                    })
                }
            }
        }
        fn edit_text<'a>(
            &'a self,
            chat: ChatId,
            message: MessageId,
            text: &'a Html,
            keyboard: Option<InlineKeyboard>,
        ) -> ApiFuture<'a, ()> {
            self.inner.edit_text(chat, message, text, keyboard)
        }
        fn answer_callback<'a>(
            &'a self,
            query: &'a CallbackQueryId,
            text: Option<&'a str>,
            alert: bool,
        ) -> ApiFuture<'a, ()> {
            self.inner.answer_callback(query, text, alert)
        }
        fn get_chat_member(&self, chat: ChatId, user: UserId) -> ApiFuture<'_, MemberStatus> {
            self.inner.get_chat_member(chat, user)
        }
        fn send_document<'a>(
            &'a self,
            chat: ChatId,
            file_name: &'a str,
            bytes: Vec<u8>,
        ) -> ApiFuture<'a, MessageId> {
            self.inner.send_document(chat, file_name, bytes)
        }
        fn set_my_commands<'a>(
            &'a self,
            scope: BotCommandScope,
            lang: Option<Lang>,
            commands: &'a [BotCommand],
        ) -> ApiFuture<'a, ()> {
            self.inner.set_my_commands(scope, lang, commands)
        }
        fn get_file_meta<'a>(&'a self, file_id: &'a FileId) -> ApiFuture<'a, FileInfo> {
            self.inner.get_file_meta(file_id)
        }
        fn download<'a>(&'a self, path: &'a str, limit: u64) -> ApiFuture<'a, Vec<u8>> {
            self.inner.download(path, limit)
        }
    }

    struct H {
        engine: Engine<SqliteStorage>,
        tg: Arc<FakeTelegram>,
        clock: FakeClock,
        db: SqliteStorage,
        metrics: Arc<ProcessMetrics>,
    }

    fn utc(y: i32, m: u32, d: u32, hh: u32, mm: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, hh, mm, 0).unwrap()
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    /// Fixture setup time, long before every slot.
    fn setup_time() -> DateTime<Utc> {
        utc(2026, 1, 1, 0, 0)
    }

    async fn harness_with(mode: SchedulerMode, catch_up_days: u8, panic_on: Option<i64>) -> H {
        let special = panic_on.map(|chat| (chat, Behavior::Panic));
        harness_custom(mode, catch_up_days, special).await
    }

    async fn harness_custom(
        mode: SchedulerMode,
        catch_up_days: u8,
        special: Option<(i64, Behavior)>,
    ) -> H {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let clock = FakeClock::new(setup_time());
        let tg = FakeTelegram::shared();
        let api: crate::telegram::SharedTelegram = match special {
            Some((chat, behavior)) => Arc::new(Wrapped {
                inner: tg.clone(),
                chat: ChatId(chat),
                behavior,
            }),
            None => tg.clone(),
        };
        let metrics = Arc::new(ProcessMetrics::new(setup_time()));
        let mut deps = Deps::new(api, db.clone(), clock.shared(), Lang::Ru);
        deps.maintainer.metrics = metrics.clone();
        let config = SchedulerConfig {
            mode,
            tick_seconds: 60,
            catch_up_days,
        };
        H {
            engine: Engine::new(deps, &config),
            tg,
            clock,
            db,
            metrics,
        }
    }

    async fn harness() -> H {
        harness_with(SchedulerMode::Live, 1, None).await
    }

    impl H {
        async fn tick_at(&self, now: DateTime<Utc>) -> TickReport {
            self.clock.set_utc(now);
            self.engine.tick(now).await.unwrap()
        }

        /// Active chat with reminders on; `last = None` means never processed.
        async fn chat(&self, id: i64, tz: Tz, minute: u16, last: Option<NaiveDate>) {
            let at = setup_time();
            let mut tx = self.db.begin().await.unwrap();
            tx.ensure_chat(
                id,
                ChatKind::Group,
                Some("ru"),
                &ChatDefaults::default(),
                at,
            )
            .await
            .unwrap();
            tx.set_chat_notifications_enabled(id, true, at)
                .await
                .unwrap();
            tx.set_chat_timezone(id, tz, at).await.unwrap();
            tx.set_chat_notify_minute(id, minute, at).await.unwrap();
            if let Some(last) = last {
                tx.set_chat_last_processed_date(id, last).await.unwrap();
            }
            tx.commit().await.unwrap();
        }

        async fn set_policy(&self, id: i64, policy: Feb29Policy) {
            let mut tx = self.db.begin().await.unwrap();
            tx.set_chat_feb29_policy(id, policy, setup_time())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        async fn record_at(
            &self,
            chat: i64,
            name: &str,
            d: u32,
            m: u32,
            set_at: DateTime<Utc>,
        ) -> i64 {
            let new = NewBirthday {
                name: PersonName::from_stored(name.to_owned()),
                day_month: Some(DayMonth::new(d, m).unwrap()),
                year: None,
                username: None,
                notes: None,
                source: BirthdaySource::Input,
                review_reason: None,
                warnings: Vec::new(),
                date_set_at: unix_ts(set_at),
                created_by: None,
            };
            let mut tx = self.db.begin().await.unwrap();
            let id = tx.insert_birthday(chat, &new, set_at).await.unwrap();
            tx.commit().await.unwrap();
            id
        }

        async fn record(&self, chat: i64, name: &str, d: u32, m: u32) -> i64 {
            self.record_at(chat, name, d, m, setup_time()).await
        }

        async fn needs_review(&self, chat: i64, name: &str, d: u32, m: u32) -> i64 {
            let new = NewBirthday {
                name: PersonName::from_stored(name.to_owned()),
                day_month: Some(DayMonth::new(d, m).unwrap()),
                year: None,
                username: None,
                notes: None,
                source: BirthdaySource::Legacy,
                review_reason: Some("name_charset"),
                warnings: Vec::new(),
                date_set_at: 0,
                created_by: None,
            };
            let mut tx = self.db.begin().await.unwrap();
            let id = tx.insert_birthday(chat, &new, setup_time()).await.unwrap();
            tx.commit().await.unwrap();
            id
        }

        async fn get_chat(&self, id: i64) -> Chat {
            let mut conn = self.db.session().await.unwrap();
            conn.get_chat(id).await.unwrap().unwrap()
        }

        async fn deliveries_of(&self, chat: i64) -> Vec<Delivery> {
            let ids: Vec<i64> =
                sqlx::query_scalar("SELECT id FROM deliveries WHERE chat_id = ? ORDER BY id")
                    .bind(chat)
                    .fetch_all(self.db.pool())
                    .await
                    .unwrap();
            let mut conn = self.db.session().await.unwrap();
            let mut out = Vec::new();
            for id in ids {
                out.push(conn.get_delivery(id).await.unwrap().unwrap());
            }
            out
        }

        fn texts(&self, chat: i64) -> Vec<String> {
            self.tg
                .sent_to(ChatId(chat))
                .into_iter()
                .map(|m| m.text)
                .collect()
        }
    }

    // ---- slots ----

    #[tokio::test]
    async fn vladivostok_slot_fires_at_21_utc_previous_day() {
        let h = harness().await;
        h.chat(1, VLADIVOSTOK, 7 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv Plorb", 15, 3).await;
        h.record(1, "Other Day", 16, 3).await;
        // 20:59 UTC on 14.03 = 06:59 on 15.03 in Vladivostok: not yet.
        h.tick_at(utc(2026, 3, 14, 20, 59)).await;
        assert!(h.tg.sent().is_empty());
        h.tick_at(utc(2026, 3, 14, 21, 0)).await;
        let texts = h.texts(1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Qwzxv Plorb"));
        assert!(!texts[0].contains("Other Day"));
        // Further ticks the same day send nothing.
        h.tick_at(utc(2026, 3, 14, 21, 1)).await;
        h.tick_at(utc(2026, 3, 15, 10, 0)).await;
        assert_eq!(h.texts(1).len(), 1);
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 15))
        );
    }

    #[tokio::test]
    async fn restart_before_slot_sends_at_slot_and_after_send_no_duplicate() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
        // Restart at 06:30 UTC: recover + first tick, slot 07:00 UTC not yet.
        h.clock.set_utc(utc(2026, 3, 14, 6, 30));
        h.engine.recover().await.unwrap();
        h.tick_at(utc(2026, 3, 14, 6, 30)).await;
        assert!(h.tg.sent().is_empty());
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(h.texts(1).len(), 1);
        // Restart at 07:05 UTC after the send: a new engine over the same
        // database sends nothing.
        h.clock.set_utc(utc(2026, 3, 14, 7, 5));
        h.engine.recover().await.unwrap();
        let report = h.tick_at(utc(2026, 3, 14, 7, 5)).await;
        assert_eq!(report.created, 0);
        assert_eq!(h.texts(1).len(), 1);
        let ds = h.deliveries_of(1).await;
        assert_eq!(ds.len(), 1);
        assert_eq!(ds[0].status, DeliveryStatus::Sent);
    }

    #[tokio::test]
    async fn downtime_catch_up_on_first_tick() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
        h.tick_at(utc(2026, 3, 14, 6, 50)).await;
        assert!(h.tg.sent().is_empty());
        // Down 06:50–08:00 UTC; the first tick after the start catches up.
        h.engine.recover().await.unwrap();
        h.tick_at(utc(2026, 3, 14, 8, 0)).await;
        assert_eq!(h.texts(1).len(), 1);
        let d = &h.deliveries_of(1).await[0];
        assert_eq!(d.sent_at, Some(unix_ts(utc(2026, 3, 14, 8, 0))));
        assert_eq!(d.due_at, unix_ts(utc(2026, 3, 14, 7, 0)));
    }

    #[tokio::test]
    async fn two_days_down_sends_only_yesterday_and_counts_skipped() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 12))).await;
        h.record(1, "Before Yesterday", 13, 3).await;
        h.record(1, "Yesterday Qwz", 14, 3).await;
        // 15.03 06:00 UTC = 09:00 MSK: today's slot not yet; 13.03 too old.
        let report = h.tick_at(utc(2026, 3, 15, 6, 0)).await;
        assert_eq!(report.skipped_too_old, 1);
        assert_eq!(h.metrics.counters(0).skipped_too_old, 1);
        let texts = h.texts(1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Yesterday Qwz"));
        assert!(texts[0].contains("Вчера"));
        assert!(!texts[0].contains("Before Yesterday"));
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 14))
        );
        // The skipped range is counted once.
        let again = h.tick_at(utc(2026, 3, 15, 6, 1)).await;
        assert_eq!(again.skipped_too_old, 0);
    }

    #[tokio::test]
    async fn first_chat_403_does_not_block_others() {
        let h = harness().await;
        for id in [1, 2, 3] {
            h.chat(id, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
            h.record(id, "Qwzxv", 14, 3).await;
        }
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::chat_gone(ChatGoneReason::Kicked),
        );
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.chats_gone, 1);
        assert_eq!(h.texts(2).len(), 1);
        assert_eq!(h.texts(3).len(), 1);
        let gone = h.get_chat(1).await;
        assert_eq!(gone.status, ChatStatus::BotRemoved);
        assert_eq!(gone.status_reason.as_deref(), Some("kicked"));
        let d = &h.deliveries_of(1).await[0];
        assert_eq!(d.status, DeliveryStatus::Failed);
        assert_eq!(d.last_error.as_deref(), Some(CODE_CHAT_GONE));
        // A removed chat is not planned any more.
        let next = h.tick_at(utc(2026, 3, 15, 7, 0)).await;
        assert_eq!(next.chats, 2);
    }

    #[tokio::test]
    async fn berlin_dst_gap_slot_moves_to_0300_local() {
        let h = harness().await;
        // 29.03.2026: 02:00 → 03:00 in Berlin; 02:30 does not exist.
        h.chat(1, BERLIN, 2 * 60 + 30, Some(day(2026, 3, 28))).await;
        h.record(1, "Qwzxv", 29, 3).await;
        // 03:00 CEST = 01:00 UTC.
        h.tick_at(utc(2026, 3, 29, 0, 59)).await;
        assert!(h.tg.sent().is_empty());
        h.tick_at(utc(2026, 3, 29, 1, 0)).await;
        assert_eq!(h.texts(1).len(), 1);
        assert_eq!(
            h.deliveries_of(1).await[0].due_at,
            unix_ts(utc(2026, 3, 29, 1, 0))
        );
    }

    #[tokio::test]
    async fn record_set_after_slot_is_not_sent_suddenly() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record_at(1, "Late Qwz", 14, 3, utc(2026, 3, 14, 7, 30))
            .await;
        h.record_at(1, "Early Qwz", 14, 3, utc(2026, 3, 14, 6, 0))
            .await;
        h.engine.recover().await.unwrap();
        // Catch-up at 08:00: the record set at 07:30 (after the 07:00 slot)
        // does not go out.
        h.tick_at(utc(2026, 3, 14, 8, 0)).await;
        let texts = h.texts(1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Early Qwz"));
        assert!(!texts[0].contains("Late Qwz"));
    }

    #[tokio::test]
    async fn needs_review_is_not_sent() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.needs_review(1, "Review Qwz", 14, 3).await;
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.created, 0);
        assert!(h.tg.sent().is_empty());
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 14))
        );
    }

    #[tokio::test]
    async fn disabled_and_removed_chats_are_not_planned() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.chat(2, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
        h.record(2, "Qwzxv", 14, 3).await;
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_notifications_enabled(1, false, setup_time())
            .await
            .unwrap();
        tx.set_chat_status(2, ChatStatus::BotRemoved, Some("left"), None, setup_time())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.chats, 0);
        assert!(h.tg.sent().is_empty());
        // last_processed_date is frozen while the chat is not planned.
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 13))
        );
    }

    #[tokio::test]
    async fn resume_rule_enable_before_and_after_slot_no_catch_up() {
        // Before the slot: today's slot still goes, earlier days do not.
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 7))).await;
        h.record(1, "Week Ago", 10, 3).await;
        h.record(1, "Today Qwz", 14, 3).await;
        let enable_at = utc(2026, 3, 14, 6, 0);
        let mut tx = h.db.begin().await.unwrap();
        let resume = crate::schedule::resume_last_processed(enable_at, MOSCOW, 600);
        tx.set_chat_last_processed_date(1, resume).await.unwrap();
        tx.commit().await.unwrap();
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        let texts = h.texts(1);
        assert_eq!(texts.len(), 1);
        assert!(texts[0].contains("Today Qwz"));
        assert!(!texts[0].contains("Week Ago"));

        // After the slot: nothing today, nothing for the days away.
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 7))).await;
        h.record(1, "Today Qwz", 14, 3).await;
        let enable_at = utc(2026, 3, 14, 8, 0);
        let mut tx = h.db.begin().await.unwrap();
        let resume = crate::schedule::resume_last_processed(enable_at, MOSCOW, 600);
        tx.set_chat_last_processed_date(1, resume).await.unwrap();
        tx.commit().await.unwrap();
        let report = h.tick_at(utc(2026, 3, 14, 8, 1)).await;
        assert_eq!(report.skipped_too_old, 0);
        assert!(h.tg.sent().is_empty());
    }

    #[tokio::test]
    async fn last_tick_and_last_successful_delivery_in_meta() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
        let now = utc(2026, 3, 14, 7, 0);
        h.tick_at(now).await;
        let mut conn = h.db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastTickAt).await.unwrap(),
            Some(now)
        );
        assert_eq!(
            conn.get_meta_time(MetaKey::LastSuccessfulDeliveryAt)
                .await
                .unwrap(),
            Some(now)
        );
    }

    #[tokio::test]
    async fn lag_metric_columns_due_at_and_sent_at() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        let d = &h.deliveries_of(1).await[0];
        // `/status` computes the lag as sent_at − due_at.
        assert_eq!(d.sent_at.unwrap() - d.due_at, 0);
    }

    #[tokio::test]
    async fn only_skipped_dates_still_advance_last_processed() {
        let h = harness_with(SchedulerMode::Live, 0, None).await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 11))).await;
        h.record(1, "Qwzxv", 13, 3).await;
        // catch_up_days = 0, before today's slot: 12.03 and 13.03 are too old.
        let report = h.tick_at(utc(2026, 3, 14, 6, 0)).await;
        assert_eq!(report.skipped_too_old, 2);
        assert!(h.tg.sent().is_empty());
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 13))
        );
    }

    // ---- 29 February ----

    async fn feb29_runs(policy: Feb29Policy) -> Vec<NaiveDate> {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2027, 2, 20))).await;
        h.set_policy(1, policy).await;
        h.record(1, "Leap Qwz", 29, 2).await;
        let mut fired = Vec::new();
        let mut date = day(2027, 2, 21);
        while date <= day(2028, 3, 5) {
            let now = Utc.from_utc_datetime(&date.and_hms_opt(7, 0, 0).unwrap());
            let before = h.tg.sent().len();
            h.tick_at(now).await;
            if h.tg.sent().len() > before {
                fired.push(date);
            }
            // Skip the uneventful middle of the year quickly.
            date = if date == day(2027, 3, 5) {
                day(2028, 2, 20)
            } else {
                date.succ_opt().unwrap()
            };
            if date == day(2028, 2, 20) {
                let mut tx = h.db.begin().await.unwrap();
                tx.set_chat_last_processed_date(1, day(2028, 2, 19))
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
            }
        }
        fired
    }

    #[tokio::test]
    async fn feb28_policy_fires_feb28_2027_and_feb29_2028_once() {
        assert_eq!(
            feb29_runs(Feb29Policy::Feb28).await,
            vec![day(2027, 2, 28), day(2028, 2, 29)]
        );
    }

    #[tokio::test]
    async fn mar1_policy_fires_mar1_2027() {
        assert_eq!(
            feb29_runs(Feb29Policy::Mar1).await,
            vec![day(2027, 3, 1), day(2028, 2, 29)]
        );
    }

    // ---- long messages ----

    #[tokio::test]
    async fn three_hundred_records_split_into_parts_no_loss_no_repeat() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        let mut names = Vec::new();
        for i in 0..300 {
            let name = format!("Synthetic Person Number {i:03} Qwzxv");
            h.record(1, &name, 14, 3).await;
            names.push(name);
        }
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        let sent = h.tg.sent_to(ChatId(1));
        assert!(
            sent.len() >= 2,
            "expected several parts, got {}",
            sent.len()
        );
        for message in &sent {
            assert!(message.text.encode_utf16().count() <= MAX_MESSAGE_UTF16);
        }
        let all: String = sent
            .iter()
            .map(|m| m.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        for name in &names {
            assert_eq!(all.matches(name.as_str()).count(), 1, "{name}");
        }
        let ds = h.deliveries_of(1).await;
        assert_eq!(ds.len(), 1, "one delivery for the slot");
        assert_eq!(ds[0].parts_sent as usize, sent.len());
        assert_eq!(ds[0].status, DeliveryStatus::Sent);
    }

    // ---- retry policy ----

    async fn single_delivery_chat(h: &H) {
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(1, "Qwzxv", 14, 3).await;
    }

    #[tokio::test]
    async fn retry_after_waits_n_plus_jitter_and_fails_after_5() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::retry_after(Duration::from_secs(5)),
        );
        let mut now = utc(2026, 3, 14, 7, 0);
        let report = h.tick_at(now).await;
        assert_eq!(report.retried, 1);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Retry);
        assert_eq!(d.last_error.as_deref(), Some(CODE_RATE_LIMITED));
        let wait = d.next_attempt_at.unwrap() - unix_ts(now);
        assert!((5..=5 + JITTER_MAX_SECONDS).contains(&wait), "{wait}");
        // Not before next_attempt_at.
        h.tick_at(now + TimeDelta::seconds(4)).await;
        assert_eq!(h.deliveries_of(1).await[0].attempts, 1);
        for _ in 0..10 {
            now += TimeDelta::seconds(60);
            h.tick_at(now).await;
        }
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Failed);
        assert_eq!(d.attempts, RATE_LIMIT_MAX_ATTEMPTS);
        assert_eq!(h.tg.call_count(Method::SendText), 5);
    }

    #[tokio::test]
    async fn transient_backoff_doubles_and_fails_after_6() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::transient("server_error"),
        );
        let mut now = utc(2026, 3, 14, 7, 0);
        h.tick_at(now).await;
        let d = h.deliveries_of(1).await.remove(0);
        let wait = d.next_attempt_at.unwrap() - unix_ts(now);
        assert!((30..=30 + JITTER_MAX_SECONDS).contains(&wait), "{wait}");
        for _ in 0..200 {
            now += TimeDelta::seconds(60);
            h.tick_at(now).await;
        }
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Failed);
        assert_eq!(d.last_error.as_deref(), Some(CODE_TRANSIENT));
        assert_eq!(d.attempts, TRANSIENT_MAX_ATTEMPTS);
        assert_eq!(h.tg.call_count(Method::SendText), 6);
    }

    #[test]
    fn compute_backoff_is_30s_times_two_pow_attempts_capped_at_30_min() {
        assert_eq!(compute_backoff(0), TimeDelta::seconds(30));
        assert_eq!(compute_backoff(1), TimeDelta::seconds(60));
        assert_eq!(compute_backoff(5), TimeDelta::seconds(960));
        assert_eq!(compute_backoff(6), TimeDelta::minutes(30));
        assert_eq!(compute_backoff(u32::MAX), TimeDelta::minutes(30));
    }

    #[tokio::test]
    async fn permanent_error_fails_at_once() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.tg.fail_next(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::permanent("bad_request"),
            1,
        );
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.failed, 1);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Failed);
        assert_eq!(d.last_error.as_deref(), Some(CODE_PERMANENT));
        assert_eq!(h.get_chat(1).await.status, ChatStatus::Active);
    }

    #[tokio::test]
    async fn transient_then_success_on_retry() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.tg.fail_next(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::transient("timeout"),
            1,
        );
        let now = utc(2026, 3, 14, 7, 0);
        h.tick_at(now).await;
        assert!(h.texts(1).is_empty());
        h.tick_at(now + TimeDelta::seconds(60)).await;
        assert_eq!(h.texts(1).len(), 1);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        assert_eq!(d.attempts, 1);
    }

    // ---- group migration ----

    #[tokio::test]
    async fn migrate_on_delivery_moves_chat_and_delivers_same_tick() {
        let h = harness().await;
        let old = -100;
        let new = -1_001_000_000_100;
        h.chat(old, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(old, "Qwzxv", 14, 3).await;
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(old)),
            ApiError::migrated(ChatId(new)),
        );
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.sent, 1);
        assert_eq!(h.texts(new).len(), 1);
        let old_chat = h.get_chat(old).await;
        assert_eq!(old_chat.status, ChatStatus::Migrated);
        assert_eq!(old_chat.migrated_to, Some(new));
        let moved = h.deliveries_of(new).await;
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].status, DeliveryStatus::Sent);
        // The new chat inherited last_processed_date: no repeat.
        let again = h.tick_at(utc(2026, 3, 14, 7, 1)).await;
        assert_eq!(again.created, 0);
        assert_eq!(h.texts(new).len(), 1);
    }

    // ---- panic isolation ----

    #[tokio::test]
    async fn panic_in_one_chat_does_not_stop_tick_and_is_counted() {
        let h = harness_with(SchedulerMode::Live, 1, Some(1)).await;
        for id in [1, 2] {
            h.chat(id, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
            h.record(id, "Qwzxv", 14, 3).await;
        }
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.panics, 1);
        assert_eq!(h.metrics.counters(0).chat_tick_panics, 1);
        assert_eq!(h.texts(2).len(), 1);
        // The attempt of the panicking chat was closed (not left sending).
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Retry);
        assert_eq!(d.last_error.as_deref(), Some(CODE_PANIC));
        assert_eq!(d.attempts, 1);
    }

    // ---- idempotency ----

    /// A delivery of 300 records whose first part was sent before a crash.
    async fn crashed_after_first_part(h: &H) -> (Vec<String>, i64) {
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        let mut names = Vec::new();
        for i in 0..300 {
            let name = format!("Synthetic Person Number {i:03} Qwzxv");
            h.record(1, &name, 14, 3).await;
            names.push(name);
        }
        // Planning made the delivery and part 0 went out, then the process
        // died: the state is written directly.
        let slot = day(2026, 3, 14);
        let due = utc(2026, 3, 14, 7, 0);
        let mut tx = h.db.begin().await.unwrap();
        let mut conn_items = Vec::new();
        for record in tx.list_birthdays_due_on(1, 3, 14).await.unwrap() {
            conn_items.push(NewItem {
                birthday_id: record.id,
                occurrence_date: slot,
                days_before: 0,
            });
        }
        let created = tx
            .create_sending_delivery(1, slot, due, &conn_items, due)
            .await
            .unwrap();
        let CreateOutcome::Created {
            delivery_id: id, ..
        } = created
        else {
            panic!("a delivery must be created: {created:?}");
        };
        tx.set_chat_last_processed_date(1, slot).await.unwrap();
        tx.record_delivery_part_sent(id, 0, due).await.unwrap();
        tx.commit().await.unwrap();
        (names, id)
    }

    #[tokio::test]
    async fn crash_in_sending_resumes_without_repeating_parts() {
        let h = harness().await;
        let (names, id) = crashed_after_first_part(&h).await;
        // What part 0 contained, rendered the same way the engine does.
        let expected_parts = {
            let mut conn = h.db.session().await.unwrap();
            let d = conn.get_delivery(id).await.unwrap().unwrap();
            let mut recs = Vec::new();
            for item in conn.list_delivery_items(id).await.unwrap() {
                recs.push(
                    conn.get_birthday(1, item.birthday_id)
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
            let reference =
                message::reference_date(DateTime::from_timestamp(d.created_at, 0).unwrap(), MOSCOW);
            let items: Vec<ReminderItem<'_>> = recs
                .iter()
                .map(|r| ReminderItem {
                    name: r.name.as_str(),
                    username: None,
                    occurrence: day(2026, 3, 14),
                    age: None,
                })
                .collect();
            message::reminder_parts_outcome(Lang::Ru, reference, &items, None)
                .0
                .into_iter()
                .map(|p| p.plain_text())
                .collect::<Vec<_>>()
        };
        assert!(expected_parts.len() >= 2);
        let restart = utc(2026, 3, 14, 7, 2);
        h.clock.set_utc(restart);
        assert_eq!(h.engine.recover().await.unwrap(), 1);
        h.tick_at(restart).await;
        let texts = h.texts(1);
        assert_eq!(texts, expected_parts[1..].to_vec());
        let all = format!("{}\n{}", expected_parts[0], texts.join("\n"));
        for name in &names {
            assert_eq!(all.matches(name.as_str()).count(), 1, "{name}");
        }
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        assert_eq!(d.parts_sent as usize, expected_parts.len());
    }

    #[tokio::test]
    async fn record_deleted_between_parts_resends_whole_message() {
        let h = harness().await;
        let (names, _id) = crashed_after_first_part(&h).await;
        // An admin deletes the first record after part 0 went out.
        let mut tx = h.db.begin().await.unwrap();
        let first = tx.list_birthdays_due_on(1, 3, 14).await.unwrap()[0].id;
        tx.delete_birthday(1, first, Some(7), utc(2026, 3, 14, 7, 1))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let restart = utc(2026, 3, 14, 7, 2);
        h.clock.set_utc(restart);
        h.engine.recover().await.unwrap();
        h.tick_at(restart).await;
        // Nothing is lost: every remaining record is in the resent message.
        let all = h.texts(1).join("\n");
        for name in &names[1..] {
            assert_eq!(all.matches(name.as_str()).count(), 1, "{name}");
        }
        assert!(!all.contains(names[0].as_str()));
        assert_eq!(h.deliveries_of(1).await[0].status, DeliveryStatus::Sent);
    }

    #[tokio::test]
    async fn record_renamed_between_attempts_resends_whole_message() {
        let h = harness().await;
        let (_names, _id) = crashed_after_first_part(&h).await;
        let mut tx = h.db.begin().await.unwrap();
        let first = tx.list_birthdays_due_on(1, 3, 14).await.unwrap()[0].id;
        tx.update_birthday(
            1,
            first,
            &BirthdayEdit::Name(PersonName::from_stored(
                "Renamed Synthetic Qwzxv".to_owned(),
            )),
            Some(7),
            utc(2026, 3, 14, 7, 1),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let restart = utc(2026, 3, 14, 7, 2);
        h.clock.set_utc(restart);
        h.engine.recover().await.unwrap();
        h.tick_at(restart).await;
        let all = h.texts(1).join("\n");
        assert!(all.contains("Renamed Synthetic Qwzxv"));
    }

    #[tokio::test]
    async fn unique_item_key_prevents_second_delivery_for_same_record() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        // Time zone moved west: the local date 14.03 comes again; the item
        // key protects from a duplicate.
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_last_processed_date(1, day(2026, 3, 13))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let report = h.tick_at(utc(2026, 3, 14, 7, 5)).await;
        assert_eq!(report.created, 0);
        assert_eq!(h.texts(1).len(), 1);
    }

    // ---- modes ----

    #[tokio::test]
    async fn dry_run_records_deliveries_without_calling_telegram() {
        let h = harness_with(SchedulerMode::DryRun, 1, None).await;
        single_delivery_chat(&h).await;
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.sent, 1);
        assert_eq!(h.tg.call_count(Method::SendText), 0);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        assert_eq!(d.parts_sent, 1);
        // Exactly one delivery per (record, year), also on later ticks.
        h.tick_at(utc(2026, 3, 14, 8, 0)).await;
        assert_eq!(h.deliveries_of(1).await.len(), 1);
    }

    #[tokio::test]
    async fn off_mode_tick_and_run_do_nothing() {
        let h = harness_with(SchedulerMode::Off, 1, None).await;
        single_delivery_chat(&h).await;
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report, TickReport::default());
        h.engine.run(std::future::pending()).await.unwrap();
        assert!(h.deliveries_of(1).await.is_empty());
    }

    #[tokio::test]
    async fn run_ticks_at_once_and_stops_on_shutdown() {
        let h = harness().await;
        single_delivery_chat(&h).await;
        h.clock.set_utc(utc(2026, 3, 14, 7, 0));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let tg = h.tg.clone();
        let engine = h.engine.clone();
        let task = tokio::spawn(async move {
            engine
                .run(async {
                    let _ = rx.await;
                })
                .await
        });
        for _ in 0..200 {
            if !tg.sent().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(()).unwrap();
        task.await.unwrap().unwrap();
        assert_eq!(h.texts(1).len(), 1);
    }
    #[tokio::test]
    async fn shutdown_finishes_attempt_in_flight_without_duplicate() {
        let started = Arc::new(tokio::sync::Notify::new());
        let behavior = Behavior::Delay {
            started: started.clone(),
            wait: Duration::from_millis(300),
        };
        let h = harness_custom(SchedulerMode::Live, 1, Some((1, behavior))).await;
        single_delivery_chat(&h).await;
        // A second chat with a due slot: not claimed after the shutdown.
        h.chat(2, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(2, "Second Qwz", 14, 3).await;
        h.clock.set_utc(utc(2026, 3, 14, 7, 0));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let engine = h.engine.clone();
        let task = tokio::spawn(async move {
            engine
                .run(async {
                    let _ = rx.await;
                })
                .await
        });
        // The request to chat 1 is in flight when the shutdown comes.
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // The attempt was finished and recorded.
        assert_eq!(h.texts(1).len(), 1);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        assert_eq!(d.parts_sent, 1);
        // Nothing new was claimed after the shutdown.
        assert!(h.deliveries_of(2).await.is_empty());
        // The next start repeats nothing.
        h.clock.set_utc(utc(2026, 3, 14, 7, 1));
        assert_eq!(h.engine.recover().await.unwrap(), 0);
        h.tick_at(utc(2026, 3, 14, 7, 1)).await;
        assert_eq!(h.tg.sent_to(ChatId(1)).len(), 1);
        assert_eq!(h.texts(2).len(), 1);
    }

    #[tokio::test]
    async fn skipped_too_old_counted_once_when_chat_changes_mid_tick() {
        let h = harness_with(SchedulerMode::Live, 0, None).await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 11))).await;
        let now = utc(2026, 3, 14, 6, 0);
        h.clock.set_utc(now);
        // The chat as listed by the tick, then a handler changes the time
        // before the writing transaction.
        let listed = h.get_chat(1).await;
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_notify_minute(1, 10 * 60 + 1, setup_time())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let mut report = TickReport::default();
        h.engine
            .process_chat(listed, now, &AtomicBool::new(false), &mut report)
            .await
            .unwrap();
        assert_eq!(report.skipped_too_old, 0);
        assert_eq!(h.metrics.counters(0).skipped_too_old, 0);
        assert_eq!(
            h.get_chat(1).await.last_processed_date,
            Some(day(2026, 3, 11))
        );
        // The next tick goes through and counts the two dates once.
        let report = h.tick_at(now + TimeDelta::seconds(60)).await;
        assert_eq!(report.skipped_too_old, 2);
        assert_eq!(h.metrics.counters(0).skipped_too_old, 2);
        h.tick_at(now + TimeDelta::seconds(120)).await;
        assert_eq!(h.metrics.counters(0).skipped_too_old, 2);
    }

    /// One delivery of chat 1 left in `retry` by a transient error.
    async fn delivery_in_retry(h: &H) -> DateTime<Utc> {
        single_delivery_chat(h).await;
        h.tg.fail_next(
            Method::SendText,
            Some(ChatId(1)),
            ApiError::transient("timeout"),
            1,
        );
        let now = utc(2026, 3, 14, 7, 0);
        h.tick_at(now).await;
        assert_eq!(h.deliveries_of(1).await[0].status, DeliveryStatus::Retry);
        now + TimeDelta::seconds(60)
    }

    #[tokio::test]
    async fn delivery_to_inactive_chat_fails_chat_gone_without_api_call() {
        let h = harness().await;
        let next = delivery_in_retry(&h).await;
        let calls = h.tg.call_count(Method::SendText);
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_status(
            1,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            setup_time(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let report = h.tick_at(next).await;
        assert_eq!(report.failed, 1);
        assert_eq!(h.tg.call_count(Method::SendText), calls);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Failed);
        assert_eq!(d.last_error.as_deref(), Some(CODE_CHAT_GONE));
    }

    #[tokio::test]
    async fn retry_after_notifications_off_is_closed_without_api_call() {
        let h = harness().await;
        let next = delivery_in_retry(&h).await;
        let calls = h.tg.call_count(Method::SendText);
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_notifications_enabled(1, false, setup_time())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let report = h.tick_at(next).await;
        assert_eq!(report.failed, 0);
        assert_eq!(report.sent, 0);
        assert_eq!(h.tg.call_count(Method::SendText), calls);
        assert!(h.texts(1).is_empty());
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        let mut conn = h.db.session().await.unwrap();
        assert!(conn
            .list_pending_deliveries(next, PENDING_BATCH)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            conn.get_meta_time(MetaKey::LastSuccessfulDeliveryAt)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn empty_delivery_closed_sent_without_last_successful_delivery() {
        let h = harness().await;
        let next = delivery_in_retry(&h).await;
        let mut tx = h.db.begin().await.unwrap();
        let record = tx.list_birthdays_due_on(1, 3, 14).await.unwrap()[0].id;
        tx.delete_birthday(1, record, Some(7), utc(2026, 3, 14, 7, 0))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let calls = h.tg.call_count(Method::SendText);
        h.tick_at(next).await;
        assert_eq!(h.tg.call_count(Method::SendText), calls);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
        let mut conn = h.db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastSuccessfulDeliveryAt)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn second_migrate_in_attempt_retries_with_code_migrated() {
        let h = harness().await;
        let old = -100;
        let new = -1_001_000_000_100;
        let newer = -1_001_000_000_200;
        h.chat(old, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(old, "Qwzxv", 14, 3).await;
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(old)),
            ApiError::migrated(ChatId(new)),
        );
        h.tg.fail_always(
            Method::SendText,
            Some(ChatId(new)),
            ApiError::migrated(ChatId(newer)),
        );
        let report = h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(report.retried, 1);
        let d = h.deliveries_of(new).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Retry);
        assert_eq!(d.last_error.as_deref(), Some(CODE_MIGRATED));
        assert!(h.tg.sent().is_empty());
    }

    #[tokio::test]
    async fn chat_migrated_between_claim_and_attempt_is_delivered_to_new_id() {
        let h = harness().await;
        let old = -100;
        let new = -1_001_000_000_100;
        h.chat(old, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.record(old, "Qwzxv", 14, 3).await;
        h.tg.fail_next(
            Method::SendText,
            Some(ChatId(old)),
            ApiError::transient("timeout"),
            1,
        );
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        let id = h.deliveries_of(old).await[0].id;
        let now = utc(2026, 3, 14, 7, 1);
        h.clock.set_utc(now);
        let claimed = h.engine.claim_delivery(id, now).await.unwrap();
        assert_eq!(claimed.chat_id, old);
        // A handler migrates the group after the claim.
        let mut tx = h.db.begin().await.unwrap();
        tx.migrate_chat(old, new, now).await.unwrap();
        tx.commit().await.unwrap();
        let mut report = TickReport::default();
        h.engine.deliver(claimed, now, &mut report).await;
        assert_eq!(report.sent, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(h.texts(new).len(), 1);
        let d = h.deliveries_of(new).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Sent);
    }

    #[tokio::test]
    async fn internal_error_in_attempt_closes_with_retry_internal() {
        let h = harness().await;
        let next = delivery_in_retry(&h).await;
        // A corrupt stored value makes the attempt fail on storage.
        let mut conn = h.db.pool().acquire().await.unwrap();
        for sql in [
            "PRAGMA ignore_check_constraints = ON",
            "UPDATE birthdays SET source = 'corrupt' WHERE chat_id = 1",
            "PRAGMA ignore_check_constraints = OFF",
        ] {
            sqlx::query(sql).execute(&mut *conn).await.unwrap();
        }
        drop(conn);
        let calls = h.tg.call_count(Method::SendText);
        let report = h.tick_at(next).await;
        assert_eq!(report.retried, 1);
        assert_eq!(h.tg.call_count(Method::SendText), calls);
        let d = h.deliveries_of(1).await.remove(0);
        assert_eq!(d.status, DeliveryStatus::Retry);
        assert_eq!(d.last_error.as_deref(), Some(CODE_INTERNAL));
        assert_eq!(d.attempts, 2);
    }

    // ---- offsets, age and templates ----

    impl H {
        async fn set_offsets(&self, id: i64, offsets: &[u8]) {
            let mut tx = self.db.begin().await.unwrap();
            for k in [0u8, 1, 3, 7] {
                tx.set_chat_notify_offset(id, k, offsets.contains(&k), setup_time())
                    .await
                    .unwrap();
            }
            tx.commit().await.unwrap();
        }

        async fn set_year(&self, id: i64, year: u16) {
            sqlx::query("UPDATE birthdays SET year = ? WHERE id = ?")
                .bind(i64::from(year))
                .bind(id)
                .execute(self.db.pool())
                .await
                .unwrap();
        }

        async fn set_template(&self, id: i64, text: &str) {
            let mut tx = self.db.begin().await.unwrap();
            tx.set_chat_template(id, Some(text), setup_time())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        /// Ticks at 07:00 UTC of every day in `from..=to`; returns the dates with
        /// a message and their texts.
        async fn run_days(&self, from: NaiveDate, to: NaiveDate) -> Vec<(NaiveDate, String)> {
            let mut out = Vec::new();
            let mut date = from;
            while date <= to {
                let now = Utc.from_utc_datetime(&date.and_hms_opt(7, 0, 0).unwrap());
                let before = self.tg.sent().len();
                self.tick_at(now).await;
                // A repeated tick the same day sends nothing (key includes k).
                self.tick_at(now + TimeDelta::minutes(5)).await;
                for message in self.tg.sent().into_iter().skip(before) {
                    out.push((date, message.text));
                }
                date = date.succ_opt().unwrap();
            }
            out
        }
    }

    #[tokio::test]
    async fn offsets_0_and_3_remind_three_days_before_and_on_the_day() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2027, 3, 13))).await;
        h.set_offsets(1, &[0, 3]).await;
        h.record(1, "Qwzxv Plorb", 18, 3).await;
        let sent = h.run_days(day(2027, 3, 14), day(2027, 3, 19)).await;
        let dates: Vec<NaiveDate> = sent.iter().map(|(d, _)| *d).collect();
        assert_eq!(dates, vec![day(2027, 3, 15), day(2027, 3, 18)]);
        assert!(
            sent[0]
                .1
                .starts_with("🎂 Через 3 дня (18.03) день рождения:"),
            "{}",
            sent[0].1
        );
        assert!(
            sent[1].1.starts_with("🎂 Сегодня день рождения:"),
            "{}",
            sent[1].1
        );
        // One delivery item per offset.
        let keys: Vec<i64> =
            sqlx::query_scalar("SELECT days_before FROM delivery_items ORDER BY days_before")
                .fetch_all(h.db.pool())
                .await
                .unwrap();
        assert_eq!(keys, vec![0, 3]);
    }

    #[tokio::test]
    async fn feb29_feb28_policy_offset_1() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2027, 2, 20))).await;
        h.set_offsets(1, &[1]).await;
        h.record(1, "Leap Qwz", 29, 2).await;
        let first = h.run_days(day(2027, 2, 21), day(2027, 3, 3)).await;
        assert_eq!(
            first.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
            vec![day(2027, 2, 27)]
        );
        assert!(first[0].1.contains("Завтра (28.02)"), "{}", first[0].1);
        let mut tx = h.db.begin().await.unwrap();
        tx.set_chat_last_processed_date(1, day(2028, 2, 20))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let second = h.run_days(day(2028, 2, 21), day(2028, 3, 3)).await;
        assert_eq!(
            second.iter().map(|(d, _)| *d).collect::<Vec<_>>(),
            vec![day(2028, 2, 28)]
        );
        assert!(second[0].1.contains("Завтра (29.02)"), "{}", second[0].1);
    }

    #[tokio::test]
    async fn age_is_shown_when_the_year_is_known() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        let with_year = h.record(1, "Qwzxv Plorb", 14, 3).await;
        h.set_year(with_year, 1991).await;
        h.record(1, "Zyxw Vut", 14, 3).await;
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        let text = h.texts(1).remove(0);
        assert!(text.contains("• Qwzxv Plorb — 35 лет"), "{text}");
        assert!(text.contains("• Zyxw Vut\n"), "{text}");
    }

    #[tokio::test]
    async fn chat_template_is_used_and_invalid_one_falls_back() {
        let h = harness().await;
        h.chat(1, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        h.chat(2, MOSCOW, 10 * 60, Some(day(2026, 3, 13))).await;
        let id = h.record(1, "Qwzxv Plorb", 14, 3).await;
        h.set_year(id, 1991).await;
        h.record(2, "Zyxw Vut", 14, 3).await;
        h.set_template(1, "Ура, {name}! Тебе {age} 🎉").await;
        h.set_template(2, "{bogus}").await;
        h.tick_at(utc(2026, 3, 14, 7, 0)).await;
        assert_eq!(
            h.texts(1),
            vec!["🎂 Сегодня день рождения:\nУра, Qwzxv Plorb! Тебе 35 🎉".to_owned()]
        );
        let fallback = h.texts(2).remove(0);
        assert!(fallback.contains("• Zyxw Vut"), "{fallback}");
        assert!(fallback.contains("Не забудьте поздравить"), "{fallback}");
    }
}
