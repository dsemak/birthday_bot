//! Backend-neutral interface of the storage.
//!
//! All repository traits share one receiver (a session or a transaction), so
//! one transaction can span several areas; method names therefore carry the
//! area noun (`get_birthday`, `get_chat`). Futures are `Send` for tokio tasks.

use std::future::Future;
use std::path::Path;

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use chrono_tz::Tz;

use super::birthdays::{Birthday, BirthdayEdit, BirthdayTotals, NewBirthday};
use super::change_log::{ChangeAction, ChangeLogEntry};
use super::chats::{
    Chat, ChatDefaults, ChatKind, ChatStatus, ChatStatusCounts, ForgetReport, MigrateOutcome,
    RemovedChat,
};
use super::deliveries::{
    CreateOutcome, Delivery, DeliveryCounts, DeliveryItem, DeliveryWindowCounts, NewItem,
};
use super::dialogs::{DialogRow, StepUpdate};
use super::meta::MetaKey;
use super::StorageError;
use crate::domain::{DayMonth, Feb29Policy, Limits, PersonName};
use crate::i18n::Lang;

/// Outcome of a quick integrity check of the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    /// No problems found.
    Ok,
    /// Problems found.
    Damaged {
        /// Number of reported problems.
        problems: usize,
    },
}

/// A database backend: owns the connections and hands out sessions and
/// transactions.
pub trait Storage: Clone + Send + Sync + 'static {
    /// Autocommit session for reads and single-statement writes.
    type Session: Repositories + Send;
    /// Write transaction; takes the write lock at once.
    type Transaction: Transaction + Send;
    /// Read transaction over one consistent snapshot.
    type ReadTransaction: Transaction + Send;

    /// Opens an autocommit session.
    fn session(&self) -> impl Future<Output = Result<Self::Session, StorageError>> + Send;

    /// Opens a write transaction. Taking the write lock at once means it never
    /// fails on a lock upgrade; a concurrent writer waits.
    fn begin(&self) -> impl Future<Output = Result<Self::Transaction, StorageError>> + Send;

    /// Opens a read transaction for several reads from one snapshot.
    fn begin_read(
        &self,
    ) -> impl Future<Output = Result<Self::ReadTransaction, StorageError>> + Send;

    /// Applies every pending migration; a failed migration is rolled back.
    fn migrate(&self) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Known but unapplied migration versions, ascending. Read-only.
    fn pending_migrations(&self) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send;

    /// Applied migration versions, ascending.
    fn applied_migrations(&self) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send;

    /// Runs a quick integrity check; a check that cannot run is [`StorageError::Open`].
    fn check_integrity(&self) -> impl Future<Output = Result<Integrity, StorageError>> + Send;

    /// Whether the database has no tables at all.
    fn is_empty(&self) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Writes a consistent copy of the live database to the new file `path`.
    fn snapshot_to(&self, path: &Path) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Size of the database in bytes.
    fn size_bytes(&self) -> impl Future<Output = Result<u64, StorageError>> + Send;

    /// Makes committed deletions unrecoverable from backend side files.
    /// Best effort: failures are logged, not returned.
    fn scrub_deleted(&self) -> impl Future<Output = ()> + Send;

    /// Closes every connection, waiting for borrowed ones to return.
    fn close(&self) -> impl Future<Output = ()> + Send;

    /// Closes every connection and leaves the database in a single file.
    fn close_and_flush(&self) -> impl Future<Output = Result<(), StorageError>> + Send;
}

/// A transaction: dropping it without [`Transaction::commit`] rolls back.
pub trait Transaction: Repositories {
    /// Commits the transaction.
    fn commit(self) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Rolls the transaction back explicitly.
    fn rollback(self) -> impl Future<Output = Result<(), StorageError>> + Send;
}

/// Every repository of the storage on one receiver.
pub trait Repositories:
    BirthdayRepository
    + ChatRepository
    + DeliveryRepository
    + DialogRepository
    + MetaRepository
    + ChangeLogRepository
    + StatsRepository
{
}

impl<T> Repositories for T where
    T: BirthdayRepository
        + ChatRepository
        + DeliveryRepository
        + DialogRepository
        + MetaRepository
        + ChangeLogRepository
        + StatsRepository
{
}

/// Birthday records of a chat.
pub trait BirthdayRepository {
    /// Inserts a record without quota checks or a journal row; returns its id.
    fn insert_birthday(
        &mut self,
        chat_id: i64,
        new: &NewBirthday,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<i64, StorageError>> + Send;

    /// Creates a record under the chat quotas and journals it; returns its id.
    fn create_birthday(
        &mut self,
        chat_id: i64,
        actor_user_id: Option<i64>,
        new: &NewBirthday,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<i64, StorageError>> + Send;

    /// Applies one edit and journals it; returns the updated record.
    fn update_birthday(
        &mut self,
        chat_id: i64,
        id: i64,
        edit: &BirthdayEdit,
        actor_user_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<Birthday, StorageError>> + Send;

    /// Deletes a record of the chat and journals it.
    fn delete_birthday(
        &mut self,
        chat_id: i64,
        id: i64,
        actor_user_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Reads a record of the chat.
    fn get_birthday(
        &mut self,
        chat_id: i64,
        id: i64,
    ) -> impl Future<Output = Result<Option<Birthday>, StorageError>> + Send;

    /// One page of the chat's `ok` records ordered by next date from `today`.
    fn list_birthdays_page(
        &mut self,
        chat_id: i64,
        today: NaiveDate,
        offset: u32,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// One page of the chat's `needs_review` records by id.
    fn list_needs_review_birthdays(
        &mut self,
        chat_id: i64,
        offset: u32,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// The chat's `ok` records observed on `day`.`month`.
    fn list_birthdays_due_on(
        &mut self,
        chat_id: i64,
        month: u8,
        day: u8,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// The chat's `ok` records born on 29 February.
    fn list_feb29_birthdays(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// Searches the chat's records by a substring of the name or username.
    fn search_birthdays(
        &mut self,
        chat_id: i64,
        query: &str,
        limit: u32,
        offset: u32,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// Records of the chat with the same name key and date.
    fn find_probable_duplicate_birthdays(
        &mut self,
        chat_id: i64,
        name: &PersonName,
        day_month: DayMonth,
    ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send;

    /// Number of the chat's records.
    fn count_birthdays(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;

    /// Number of the chat's `needs_review` records.
    fn count_needs_review_birthdays(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;

    /// Number of the chat's `ok` records.
    fn count_ok_birthdays(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;
}

/// Chats, their settings and notification offsets.
pub trait ChatRepository {
    /// Creates the chat row if missing; returns `true` if it was created.
    fn ensure_chat(
        &mut self,
        chat_id: i64,
        kind: ChatKind,
        language_code: Option<&str>,
        defaults: &ChatDefaults,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Reads a chat.
    fn get_chat(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<Option<Chat>, StorageError>> + Send;

    /// Active chats with reminders on after `after_chat_id`, by id.
    fn list_active_enabled_chats(
        &mut self,
        after_chat_id: Option<i64>,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<Chat>, StorageError>> + Send;

    /// Switches the chat's reminders on or off.
    fn set_chat_notifications_enabled(
        &mut self,
        chat_id: i64,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Switches reminders on for a chat that never chose; returns `true` if switched.
    fn enable_chat_notifications_if_unset(
        &mut self,
        chat_id: i64,
        resume_date: NaiveDate,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Sets the chat's time zone.
    fn set_chat_timezone(
        &mut self,
        chat_id: i64,
        timezone: Tz,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Sets the chat's reminder minute of day.
    fn set_chat_notify_minute(
        &mut self,
        chat_id: i64,
        minute: u16,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Sets the chat's leap-day policy.
    fn set_chat_feb29_policy(
        &mut self,
        chat_id: i64,
        policy: Feb29Policy,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Sets the chat's language.
    fn set_chat_language(
        &mut self,
        chat_id: i64,
        language: Lang,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Sets or clears the chat's reminder template.
    fn set_chat_template(
        &mut self,
        chat_id: i64,
        template: Option<&str>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Changes the chat's lifecycle status.
    fn set_chat_status(
        &mut self,
        chat_id: i64,
        status: ChatStatus,
        reason: Option<&'static str>,
        resume_date: Option<NaiveDate>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Records the last local date the scheduler processed for the chat.
    fn set_chat_last_processed_date(
        &mut self,
        chat_id: i64,
        date: NaiveDate,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Marks hints as shown in the chat (bit set).
    fn mark_chat_hints_shown(
        &mut self,
        chat_id: i64,
        bits: i64,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// The chat's enabled reminder offsets in days, ascending.
    fn get_chat_notify_offsets(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<Vec<u8>, StorageError>> + Send;

    /// Enables or disables one reminder offset of the chat.
    fn set_chat_notify_offset(
        &mut self,
        chat_id: i64,
        days_before: u8,
        enabled: bool,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Deletes every row of the chat; returns what was deleted.
    fn forget_chat(
        &mut self,
        chat_id: i64,
    ) -> impl Future<Output = Result<ForgetReport, StorageError>> + Send;

    /// Moves a group's data to the supergroup it migrated to.
    fn migrate_chat(
        &mut self,
        old: i64,
        new: i64,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<MigrateOutcome, StorageError>> + Send;

    /// Deletes `bot_removed` and `migrated` chats whose status changed before
    /// `cutoff`, with all their rows.
    fn delete_removed_chats(
        &mut self,
        cutoff: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<RemovedChat>, StorageError>> + Send;
}

/// Deliveries journal and its items.
pub trait DeliveryRepository {
    /// Creates a `sending` delivery with the items whose idempotency key is free.
    fn create_sending_delivery(
        &mut self,
        chat_id: i64,
        slot_date: NaiveDate,
        due_at: DateTime<Utc>,
        items: &[NewItem],
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<CreateOutcome, StorageError>> + Send;

    /// Reads a delivery.
    fn get_delivery(
        &mut self,
        id: i64,
    ) -> impl Future<Output = Result<Option<Delivery>, StorageError>> + Send;

    /// Items of a delivery.
    fn list_delivery_items(
        &mut self,
        delivery_id: i64,
    ) -> impl Future<Output = Result<Vec<DeliveryItem>, StorageError>> + Send;

    /// Records of the chat that already have an item for this occurrence and offset.
    fn list_taken_birthday_ids(
        &mut self,
        chat_id: i64,
        occurrence_date: NaiveDate,
        days_before: u8,
    ) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send;

    /// Deliveries in `retry` whose next attempt is due at `now`.
    fn list_pending_deliveries(
        &mut self,
        now: DateTime<Utc>,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<Delivery>, StorageError>> + Send;

    /// Moves deliveries left in `sending` by a crash to `retry`; returns how many.
    fn recover_sending_deliveries(
        &mut self,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;

    /// Starts a send attempt of a delivery; returns the delivery.
    fn start_delivery_attempt(
        &mut self,
        id: i64,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<Delivery, StorageError>> + Send;

    /// Records that message part `part` of a delivery was sent.
    fn record_delivery_part_sent(
        &mut self,
        id: i64,
        part: u32,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Marks a delivery `sent`.
    fn mark_delivery_sent(
        &mut self,
        id: i64,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Marks a delivery `retry`; returns the attempt count.
    fn mark_delivery_retry(
        &mut self,
        id: i64,
        next_attempt_at: DateTime<Utc>,
        code: &'static str,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<u32, StorageError>> + Send;

    /// Marks a delivery `failed` with the reason `code`.
    fn mark_delivery_failed(
        &mut self,
        id: i64,
        code: &'static str,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;
}

/// Input dialogs per (chat, user).
pub trait DialogRepository {
    /// Inserts or replaces the dialog of `row`'s chat and user.
    fn upsert_dialog(
        &mut self,
        row: &DialogRow,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Reads the dialog of a user in a chat.
    fn get_dialog(
        &mut self,
        chat_id: i64,
        user_id: i64,
    ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send;

    /// Moves a live dialog with `nonce` to the next step; `false` if none.
    fn update_dialog_step(
        &mut self,
        chat_id: i64,
        user_id: i64,
        nonce: &str,
        update: &StepUpdate<'_>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Records the prompt message of a live dialog with `nonce`; `false` if none.
    fn set_dialog_prompt(
        &mut self,
        chat_id: i64,
        user_id: i64,
        nonce: &str,
        prompt_message_id: i64,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Deletes the dialog of a user in a chat; returns the deleted row.
    fn delete_dialog(
        &mut self,
        chat_id: i64,
        user_id: i64,
    ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send;

    /// Deletes and returns a live dialog with `nonce`.
    fn take_dialog(
        &mut self,
        chat_id: i64,
        user_id: i64,
        nonce: &str,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send;

    /// Deletes the expired dialogs; returns how many.
    fn delete_expired_dialogs(
        &mut self,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;
}

/// Operational key-value values.
pub trait MetaRepository {
    /// Reads a value.
    fn get_meta(
        &mut self,
        key: MetaKey,
    ) -> impl Future<Output = Result<Option<String>, StorageError>> + Send;

    /// Inserts or replaces a value.
    fn set_meta(
        &mut self,
        key: MetaKey,
        value: &str,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// Removes a value; returns `true` if it was set.
    fn delete_meta(
        &mut self,
        key: MetaKey,
    ) -> impl Future<Output = Result<bool, StorageError>> + Send;

    /// Reads a timestamp value.
    fn get_meta_time(
        &mut self,
        key: MetaKey,
    ) -> impl Future<Output = Result<Option<DateTime<Utc>>, StorageError>> + Send;

    /// Stores a timestamp value.
    fn set_meta_time(
        &mut self,
        key: MetaKey,
        time: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;
}

/// Journal of changes without personal data.
pub trait ChangeLogRepository {
    /// Appends a journal row.
    fn record_change(
        &mut self,
        chat_id: i64,
        actor_user_id: Option<i64>,
        action: ChangeAction,
        entity_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;

    /// The chat's latest journal rows, newest first.
    fn list_changes_for_chat(
        &mut self,
        chat_id: i64,
        limit: u32,
    ) -> impl Future<Output = Result<Vec<ChangeLogEntry>, StorageError>> + Send;

    /// Deletes the journal rows older than `cutoff`; returns how many.
    fn delete_changes_older_than(
        &mut self,
        cutoff: DateTime<Utc>,
    ) -> impl Future<Output = Result<u64, StorageError>> + Send;
}

/// Aggregates and counters over all chats, for `/status` and alerts.
pub trait StatsRepository {
    /// Number of chats in each status.
    fn count_chats_by_status(
        &mut self,
    ) -> impl Future<Output = Result<ChatStatusCounts, StorageError>> + Send;

    /// Number of records over all chats.
    fn count_birthday_totals(
        &mut self,
    ) -> impl Future<Output = Result<BirthdayTotals, StorageError>> + Send;

    /// Deliveries by outcome since `since`; `started_at` separates catch-up.
    fn count_deliveries_since(
        &mut self,
        since: DateTime<Utc>,
        started_at: DateTime<Utc>,
    ) -> impl Future<Output = Result<DeliveryCounts, StorageError>> + Send;

    /// Lags in seconds of deliveries sent since `since` with slots due at or
    /// after `started_at`, unordered.
    fn list_delivery_lags_since(
        &mut self,
        since: DateTime<Utc>,
        started_at: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send;

    /// Deliveries by outcome in `(since, until]`, for the maintainer alert.
    fn count_deliveries_in_window(
        &mut self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        started_at: DateTime<Utc>,
        lag_slo: TimeDelta,
        chat_gone_error: &str,
    ) -> impl Future<Output = Result<DeliveryWindowCounts, StorageError>> + Send;
}
