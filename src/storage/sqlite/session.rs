//! Sessions and transactions of the SQLite backend: connection newtypes that
//! implement the repository traits by delegating to the area functions.

use std::future::Future;

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use chrono_tz::Tz;
use sqlx::pool::PoolConnection;
use sqlx::{Sqlite, SqliteConnection};

use super::error::query_error;
use super::{birthdays, change_log, chats, deliveries, dialogs, meta};
use crate::domain::{DayMonth, Feb29Policy, Limits, PersonName};
use crate::i18n::Lang;
use crate::storage::birthdays::{Birthday, BirthdayEdit, BirthdayTotals, NewBirthday};
use crate::storage::change_log::{ChangeAction, ChangeLogEntry};
use crate::storage::chats::{
    Chat, ChatDefaults, ChatKind, ChatStatus, ChatStatusCounts, ForgetReport, MigrateOutcome,
    RemovedChat,
};
use crate::storage::deliveries::{
    CreateOutcome, Delivery, DeliveryCounts, DeliveryItem, DeliveryWindowCounts, NewItem,
};
use crate::storage::dialogs::{DialogRow, StepUpdate};
use crate::storage::meta::MetaKey;
use crate::storage::{
    BirthdayRepository, ChangeLogRepository, ChatRepository, DeliveryRepository, DialogRepository,
    MetaRepository, StatsRepository, StorageError, Transaction,
};

/// Autocommit session on a pooled connection.
#[derive(Debug)]
pub struct SqliteSession(pub PoolConnection<Sqlite>);

/// Write transaction opened with `BEGIN IMMEDIATE`; rolls back on drop.
#[derive(Debug)]
pub struct SqliteTransaction(pub sqlx::Transaction<'static, Sqlite>);

/// Deferred read transaction over one WAL snapshot; takes no write lock.
#[derive(Debug)]
pub struct SqliteReadTransaction(pub sqlx::Transaction<'static, Sqlite>);

impl Transaction for SqliteTransaction {
    async fn commit(self) -> Result<(), StorageError> {
        self.0.commit().await.map_err(query_error)
    }

    async fn rollback(self) -> Result<(), StorageError> {
        self.0.rollback().await.map_err(query_error)
    }
}

impl Transaction for SqliteReadTransaction {
    async fn commit(self) -> Result<(), StorageError> {
        self.0.commit().await.map_err(query_error)
    }

    async fn rollback(self) -> Result<(), StorageError> {
        self.0.rollback().await.map_err(query_error)
    }
}

/// Access to the SQLx connection behind a session or a transaction.
trait AsConnection {
    fn connection(&mut self) -> &mut SqliteConnection;
}

impl AsConnection for SqliteSession {
    fn connection(&mut self) -> &mut SqliteConnection {
        &mut self.0
    }
}

impl AsConnection for SqliteTransaction {
    fn connection(&mut self) -> &mut SqliteConnection {
        &mut self.0
    }
}

impl AsConnection for SqliteReadTransaction {
    fn connection(&mut self) -> &mut SqliteConnection {
        &mut self.0
    }
}

/// Implements every repository trait for a type with [`AsConnection`].
macro_rules! impl_repositories {
    ($ty:ty) => {
        impl BirthdayRepository for $ty {
            fn insert_birthday(
                &mut self,
                chat_id: i64,
                new: &NewBirthday,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<i64, StorageError>> + Send {
                birthdays::insert(self.connection(), chat_id, new, now)
            }

            fn create_birthday(
                &mut self,
                chat_id: i64,
                actor_user_id: Option<i64>,
                new: &NewBirthday,
                limits: &Limits,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<i64, StorageError>> + Send {
                birthdays::create(self.connection(), chat_id, actor_user_id, new, limits, now)
            }

            fn update_birthday(
                &mut self,
                chat_id: i64,
                id: i64,
                edit: &BirthdayEdit,
                actor_user_id: Option<i64>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<Birthday, StorageError>> + Send {
                birthdays::update(self.connection(), chat_id, id, edit, actor_user_id, now)
            }

            fn delete_birthday(
                &mut self,
                chat_id: i64,
                id: i64,
                actor_user_id: Option<i64>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                birthdays::delete(self.connection(), chat_id, id, actor_user_id, now)
            }

            fn get_birthday(
                &mut self,
                chat_id: i64,
                id: i64,
            ) -> impl Future<Output = Result<Option<Birthday>, StorageError>> + Send {
                birthdays::get(self.connection(), chat_id, id)
            }

            fn list_birthdays_page(
                &mut self,
                chat_id: i64,
                today: NaiveDate,
                offset: u32,
                limit: u32,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::list_page(self.connection(), chat_id, today, offset, limit)
            }

            fn list_needs_review_birthdays(
                &mut self,
                chat_id: i64,
                offset: u32,
                limit: u32,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::list_needs_review(self.connection(), chat_id, offset, limit)
            }

            fn list_birthdays_due_on(
                &mut self,
                chat_id: i64,
                month: u8,
                day: u8,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::due_for_date(self.connection(), chat_id, month, day)
            }

            fn list_feb29_birthdays(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::due_feb29(self.connection(), chat_id)
            }

            fn search_birthdays(
                &mut self,
                chat_id: i64,
                query: &str,
                limit: u32,
                offset: u32,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::search(self.connection(), chat_id, query, limit, offset)
            }

            fn find_probable_duplicate_birthdays(
                &mut self,
                chat_id: i64,
                name: &PersonName,
                day_month: DayMonth,
            ) -> impl Future<Output = Result<Vec<Birthday>, StorageError>> + Send {
                birthdays::find_probable_duplicates(self.connection(), chat_id, name, day_month)
            }

            fn count_birthdays(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                birthdays::count_by_chat(self.connection(), chat_id)
            }

            fn count_needs_review_birthdays(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                birthdays::count_needs_review(self.connection(), chat_id)
            }

            fn count_ok_birthdays(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                birthdays::count_ok(self.connection(), chat_id)
            }
        }

        impl ChatRepository for $ty {
            fn ensure_chat(
                &mut self,
                chat_id: i64,
                kind: ChatKind,
                language_code: Option<&str>,
                defaults: &ChatDefaults,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<bool, StorageError>> + Send {
                chats::ensure_chat(
                    self.connection(),
                    chat_id,
                    kind,
                    language_code,
                    defaults,
                    now,
                )
            }

            fn get_chat(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<Option<Chat>, StorageError>> + Send {
                chats::get_chat(self.connection(), chat_id)
            }

            fn list_active_enabled_chats(
                &mut self,
                after_chat_id: Option<i64>,
                limit: u32,
            ) -> impl Future<Output = Result<Vec<Chat>, StorageError>> + Send {
                chats::list_active_enabled(self.connection(), after_chat_id, limit)
            }

            fn set_chat_notifications_enabled(
                &mut self,
                chat_id: i64,
                enabled: bool,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_notifications_enabled(self.connection(), chat_id, enabled, now)
            }

            fn enable_chat_notifications_if_unset(
                &mut self,
                chat_id: i64,
                resume_date: NaiveDate,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<bool, StorageError>> + Send {
                chats::enable_if_unset(self.connection(), chat_id, resume_date, now)
            }

            fn set_chat_timezone(
                &mut self,
                chat_id: i64,
                timezone: Tz,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_timezone(self.connection(), chat_id, timezone, now)
            }

            fn set_chat_notify_minute(
                &mut self,
                chat_id: i64,
                minute: u16,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_notify_minute(self.connection(), chat_id, minute, now)
            }

            fn set_chat_feb29_policy(
                &mut self,
                chat_id: i64,
                policy: Feb29Policy,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_feb29_policy(self.connection(), chat_id, policy, now)
            }

            fn set_chat_language(
                &mut self,
                chat_id: i64,
                language: Lang,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_language(self.connection(), chat_id, language, now)
            }

            fn set_chat_template(
                &mut self,
                chat_id: i64,
                template: Option<&str>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_template(self.connection(), chat_id, template, now)
            }

            fn set_chat_status(
                &mut self,
                chat_id: i64,
                status: ChatStatus,
                reason: Option<&'static str>,
                resume_date: Option<NaiveDate>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_status(self.connection(), chat_id, status, reason, resume_date, now)
            }

            fn set_chat_last_processed_date(
                &mut self,
                chat_id: i64,
                date: NaiveDate,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_last_processed_date(self.connection(), chat_id, date)
            }

            fn mark_chat_hints_shown(
                &mut self,
                chat_id: i64,
                bits: i64,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::mark_hints_shown(self.connection(), chat_id, bits)
            }

            fn get_chat_notify_offsets(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<Vec<u8>, StorageError>> + Send {
                chats::notify_offsets(self.connection(), chat_id)
            }

            fn set_chat_notify_offset(
                &mut self,
                chat_id: i64,
                days_before: u8,
                enabled: bool,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                chats::set_notify_offset(self.connection(), chat_id, days_before, enabled, now)
            }

            fn forget_chat(
                &mut self,
                chat_id: i64,
            ) -> impl Future<Output = Result<ForgetReport, StorageError>> + Send {
                chats::forget_chat(self.connection(), chat_id)
            }

            fn migrate_chat(
                &mut self,
                old: i64,
                new: i64,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<MigrateOutcome, StorageError>> + Send {
                chats::migrate_chat(self.connection(), old, new, now)
            }

            fn delete_removed_chats(
                &mut self,
                cutoff: DateTime<Utc>,
            ) -> impl Future<Output = Result<Vec<RemovedChat>, StorageError>> + Send {
                chats::delete_removed_before(self.connection(), cutoff)
            }
        }

        impl DeliveryRepository for $ty {
            fn create_sending_delivery(
                &mut self,
                chat_id: i64,
                slot_date: NaiveDate,
                due_at: DateTime<Utc>,
                items: &[NewItem],
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<CreateOutcome, StorageError>> + Send {
                deliveries::create_sending(
                    self.connection(),
                    chat_id,
                    slot_date,
                    due_at,
                    items,
                    now,
                )
            }

            fn get_delivery(
                &mut self,
                id: i64,
            ) -> impl Future<Output = Result<Option<Delivery>, StorageError>> + Send {
                deliveries::get(self.connection(), id)
            }

            fn list_delivery_items(
                &mut self,
                delivery_id: i64,
            ) -> impl Future<Output = Result<Vec<DeliveryItem>, StorageError>> + Send {
                deliveries::items(self.connection(), delivery_id)
            }

            fn list_taken_birthday_ids(
                &mut self,
                chat_id: i64,
                occurrence_date: NaiveDate,
                days_before: u8,
            ) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send {
                deliveries::taken_birthday_ids(
                    self.connection(),
                    chat_id,
                    occurrence_date,
                    days_before,
                )
            }

            fn list_pending_deliveries(
                &mut self,
                now: DateTime<Utc>,
                limit: u32,
            ) -> impl Future<Output = Result<Vec<Delivery>, StorageError>> + Send {
                deliveries::list_pending(self.connection(), now, limit)
            }

            fn recover_sending_deliveries(
                &mut self,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                deliveries::recover_sending(self.connection(), now)
            }

            fn start_delivery_attempt(
                &mut self,
                id: i64,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<Delivery, StorageError>> + Send {
                deliveries::start_attempt(self.connection(), id, now)
            }

            fn record_delivery_part_sent(
                &mut self,
                id: i64,
                part: u32,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                deliveries::record_part_sent(self.connection(), id, part, now)
            }

            fn mark_delivery_sent(
                &mut self,
                id: i64,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                deliveries::mark_sent(self.connection(), id, now)
            }

            fn mark_delivery_retry(
                &mut self,
                id: i64,
                next_attempt_at: DateTime<Utc>,
                code: &'static str,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<u32, StorageError>> + Send {
                deliveries::mark_retry(self.connection(), id, next_attempt_at, code, now)
            }

            fn mark_delivery_failed(
                &mut self,
                id: i64,
                code: &'static str,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                deliveries::mark_failed(self.connection(), id, code, now)
            }
        }

        impl DialogRepository for $ty {
            fn upsert_dialog(
                &mut self,
                row: &DialogRow,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                dialogs::upsert(self.connection(), row)
            }

            fn get_dialog(
                &mut self,
                chat_id: i64,
                user_id: i64,
            ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send {
                dialogs::get(self.connection(), chat_id, user_id)
            }

            fn update_dialog_step(
                &mut self,
                chat_id: i64,
                user_id: i64,
                nonce: &str,
                update: &StepUpdate<'_>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<bool, StorageError>> + Send {
                dialogs::update_step(self.connection(), chat_id, user_id, nonce, update, now)
            }

            fn set_dialog_prompt(
                &mut self,
                chat_id: i64,
                user_id: i64,
                nonce: &str,
                prompt_message_id: i64,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<bool, StorageError>> + Send {
                dialogs::set_prompt(
                    self.connection(),
                    chat_id,
                    user_id,
                    nonce,
                    prompt_message_id,
                    now,
                )
            }

            fn delete_dialog(
                &mut self,
                chat_id: i64,
                user_id: i64,
            ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send {
                dialogs::delete(self.connection(), chat_id, user_id)
            }

            fn take_dialog(
                &mut self,
                chat_id: i64,
                user_id: i64,
                nonce: &str,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<Option<DialogRow>, StorageError>> + Send {
                dialogs::take(self.connection(), chat_id, user_id, nonce, now)
            }

            fn delete_expired_dialogs(
                &mut self,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                dialogs::delete_expired(self.connection(), now)
            }
        }

        impl MetaRepository for $ty {
            fn get_meta(
                &mut self,
                key: MetaKey,
            ) -> impl Future<Output = Result<Option<String>, StorageError>> + Send {
                meta::get(self.connection(), key)
            }

            fn set_meta(
                &mut self,
                key: MetaKey,
                value: &str,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                meta::set(self.connection(), key, value)
            }

            fn delete_meta(
                &mut self,
                key: MetaKey,
            ) -> impl Future<Output = Result<bool, StorageError>> + Send {
                meta::delete(self.connection(), key)
            }

            fn get_meta_time(
                &mut self,
                key: MetaKey,
            ) -> impl Future<Output = Result<Option<DateTime<Utc>>, StorageError>> + Send {
                meta::get_time(self.connection(), key)
            }

            fn set_meta_time(
                &mut self,
                key: MetaKey,
                time: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                meta::set_time(self.connection(), key, time)
            }
        }

        impl ChangeLogRepository for $ty {
            fn record_change(
                &mut self,
                chat_id: i64,
                actor_user_id: Option<i64>,
                action: ChangeAction,
                entity_id: Option<i64>,
                now: DateTime<Utc>,
            ) -> impl Future<Output = Result<(), StorageError>> + Send {
                change_log::record(
                    self.connection(),
                    chat_id,
                    actor_user_id,
                    action,
                    entity_id,
                    now,
                )
            }

            fn list_changes_for_chat(
                &mut self,
                chat_id: i64,
                limit: u32,
            ) -> impl Future<Output = Result<Vec<ChangeLogEntry>, StorageError>> + Send {
                change_log::list_for_chat(self.connection(), chat_id, limit)
            }

            fn delete_changes_older_than(
                &mut self,
                cutoff: DateTime<Utc>,
            ) -> impl Future<Output = Result<u64, StorageError>> + Send {
                change_log::delete_older_than(self.connection(), cutoff)
            }
        }

        impl StatsRepository for $ty {
            fn count_chats_by_status(
                &mut self,
            ) -> impl Future<Output = Result<ChatStatusCounts, StorageError>> + Send {
                chats::count_by_status(self.connection())
            }

            fn count_birthday_totals(
                &mut self,
            ) -> impl Future<Output = Result<BirthdayTotals, StorageError>> + Send {
                birthdays::count_totals(self.connection())
            }

            fn count_deliveries_since(
                &mut self,
                since: DateTime<Utc>,
                started_at: DateTime<Utc>,
            ) -> impl Future<Output = Result<DeliveryCounts, StorageError>> + Send {
                deliveries::count_since(self.connection(), since, started_at)
            }

            fn list_delivery_lags_since(
                &mut self,
                since: DateTime<Utc>,
                started_at: DateTime<Utc>,
            ) -> impl Future<Output = Result<Vec<i64>, StorageError>> + Send {
                deliveries::lags_since(self.connection(), since, started_at)
            }

            fn count_deliveries_in_window(
                &mut self,
                since: DateTime<Utc>,
                until: DateTime<Utc>,
                started_at: DateTime<Utc>,
                lag_slo: TimeDelta,
                chat_gone_error: &str,
            ) -> impl Future<Output = Result<DeliveryWindowCounts, StorageError>> + Send {
                deliveries::count_window(
                    self.connection(),
                    since,
                    until,
                    started_at,
                    lag_slo,
                    chat_gone_error,
                )
            }
        }
    };
}

impl_repositories!(SqliteSession);
impl_repositories!(SqliteTransaction);
impl_repositories!(SqliteReadTransaction);
