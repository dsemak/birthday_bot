//! SQL of the deliveries journal: `deliveries` and `delivery_items`.
//!
//! A `sending` row holds a lease until `next_attempt_at`, so two workers never
//! send one delivery at once and an abandoned attempt is taken over later.
//! Transitions are guarded in SQL: a forbidden one is [`StorageError::NotFound`].

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use sqlx::SqliteConnection;

use super::error::query_error;
use super::{format_date, parse_date};
use crate::storage::deliveries::{
    CreateOutcome, Delivery, DeliveryCounts, DeliveryItem, DeliveryStatus, DeliveryWindowCounts,
    NewItem,
};
use crate::storage::{unix_ts, StorageError};

/// `last_error` of an attempt the process abandoned mid-send.
const INTERRUPTED_CODE: &str = "interrupted";

#[derive(sqlx::FromRow)]
struct DeliveryRow {
    id: i64,
    chat_id: i64,
    slot_date: String,
    due_at: i64,
    sent_at: Option<i64>,
    status: String,
    attempts: i64,
    next_attempt_at: Option<i64>,
    parts_sent: i64,
    last_error: Option<String>,
    created_at: i64,
    updated_at: i64,
}

impl TryFrom<DeliveryRow> for Delivery {
    type Error = StorageError;

    fn try_from(row: DeliveryRow) -> Result<Self, StorageError> {
        Ok(Self {
            id: row.id,
            chat_id: row.chat_id,
            slot_date: parse_date(&row.slot_date, "deliveries.slot_date")?,
            due_at: row.due_at,
            sent_at: row.sent_at,
            status: DeliveryStatus::parse(&row.status)?,
            attempts: u32::try_from(row.attempts).map_err(|_| StorageError::CorruptValue {
                column: "deliveries.attempts",
            })?,
            next_attempt_at: row.next_attempt_at,
            parts_sent: u32::try_from(row.parts_sent).map_err(|_| StorageError::CorruptValue {
                column: "deliveries.parts_sent",
            })?,
            last_error: row.last_error,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

/// Lease of a `sending` row; each [`record_part_sent`] renews it.
const SENDING_LEASE: TimeDelta = TimeDelta::minutes(5);

const SELECT_DELIVERY: &str = "SELECT id, chat_id, slot_date, due_at, sent_at, status, attempts, \
     next_attempt_at, parts_sent, last_error, created_at, updated_at FROM deliveries";

/// Creates a `sending` delivery with the items whose key is still free. The
/// new row already holds the lease, so the caller sends it without
/// [`start_attempt`].
///
/// [`StorageError::NotFound`] for a record of another chat and
/// [`StorageError::NotDeliverable`] for a `needs_review` one; on any error
/// the caller must roll the transaction back.
pub async fn create_sending(
    conn: &mut SqliteConnection,
    chat_id: i64,
    slot_date: NaiveDate,
    due_at: DateTime<Utc>,
    items: &[NewItem],
    now: DateTime<Utc>,
) -> Result<CreateOutcome, StorageError> {
    if items.is_empty() {
        return Ok(CreateOutcome::NothingNew { skipped: 0 });
    }
    let ts = unix_ts(now);
    let delivery_id: i64 = sqlx::query_scalar(
        "INSERT INTO deliveries (chat_id, slot_date, due_at, status, next_attempt_at, \
         last_error, created_at, updated_at) VALUES (?, ?, ?, ?, ?, NULL, ?, ?) RETURNING id",
    )
    .bind(chat_id)
    .bind(format_date(slot_date))
    .bind(unix_ts(due_at))
    .bind(DeliveryStatus::Sending.as_str())
    .bind(unix_ts(now + SENDING_LEASE))
    .bind(ts)
    .bind(ts)
    .fetch_one(&mut *conn)
    .await
    .map_err(query_error)?;

    // Only an `ok` record of this chat qualifies; a taken key is an ignored
    // UNIQUE conflict, so a reminder is never taken twice.
    let insert_item = "INSERT INTO delivery_items (delivery_id, chat_id, birthday_id, \
         occurrence_date, days_before) SELECT ?, chat_id, id, ?, ? FROM birthdays \
         WHERE id = ? AND chat_id = ? AND status = 'ok' \
         ON CONFLICT (chat_id, birthday_id, occurrence_date, days_before) DO NOTHING";
    let mut taken = Vec::with_capacity(items.len());
    let mut skipped = 0usize;
    for item in items {
        let inserted = sqlx::query(insert_item)
            .bind(delivery_id)
            .bind(format_date(item.occurrence_date))
            .bind(i64::from(item.days_before))
            .bind(item.birthday_id)
            .bind(chat_id)
            .execute(&mut *conn)
            .await
            .map_err(query_error)?
            .rows_affected();
        if inserted == 1 {
            taken.push(*item);
            continue;
        }
        let record_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM birthdays WHERE id = ? AND chat_id = ?")
                .bind(item.birthday_id)
                .bind(chat_id)
                .fetch_optional(&mut *conn)
                .await
                .map_err(query_error)?;
        match record_status.as_deref() {
            None => return Err(StorageError::NotFound),
            Some(status) if status != "ok" => {
                return Err(StorageError::NotDeliverable);
            }
            Some(_) => skipped += 1,
        }
    }

    if taken.is_empty() {
        sqlx::query("DELETE FROM deliveries WHERE id = ?")
            .bind(delivery_id)
            .execute(&mut *conn)
            .await
            .map_err(query_error)?;
        return Ok(CreateOutcome::NothingNew { skipped });
    }
    Ok(CreateOutcome::Created {
        delivery_id,
        items: taken,
        skipped,
    })
}

/// Reads a delivery.
pub async fn get(conn: &mut SqliteConnection, id: i64) -> Result<Option<Delivery>, StorageError> {
    let row: Option<DeliveryRow> = sqlx::query_as(&format!("{SELECT_DELIVERY} WHERE id = ?"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_error)?;
    row.map(Delivery::try_from).transpose()
}

/// Items of a delivery, in insertion order.
pub async fn items(
    conn: &mut SqliteConnection,
    delivery_id: i64,
) -> Result<Vec<DeliveryItem>, StorageError> {
    let rows: Vec<(i64, i64, i64, String, i64)> = sqlx::query_as(
        "SELECT delivery_id, chat_id, birthday_id, occurrence_date, days_before \
         FROM delivery_items WHERE delivery_id = ? ORDER BY rowid",
    )
    .bind(delivery_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    rows.into_iter()
        .map(
            |(delivery_id, chat_id, birthday_id, occurrence, days_before)| {
                Ok(DeliveryItem {
                    delivery_id,
                    chat_id,
                    birthday_id,
                    occurrence_date: parse_date(&occurrence, "delivery_items.occurrence_date")?,
                    days_before: u8::try_from(days_before).map_err(|_| {
                        StorageError::CorruptValue {
                            column: "delivery_items.days_before",
                        }
                    })?,
                })
            },
        )
        .collect()
}

/// Ids of the chat's records that already have an item for
/// `(occurrence_date, days_before)`, ascending. A read-side filter only.
pub async fn taken_birthday_ids(
    conn: &mut SqliteConnection,
    chat_id: i64,
    occurrence_date: NaiveDate,
    days_before: u8,
) -> Result<Vec<i64>, StorageError> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT birthday_id FROM delivery_items \
         WHERE chat_id = ? AND occurrence_date = ? AND days_before = ? ORDER BY birthday_id",
    )
    .bind(chat_id)
    .bind(format_date(occurrence_date))
    .bind(i64::from(days_before))
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(ids)
}

/// Filter of [`list_pending`]. The `IN` list must match the partial index
/// declaration verbatim, or SQLite cannot prove the index usable and scans.
const PENDING_FILTER: &str =
    "WHERE status IN ('sending','retry') AND next_attempt_at <= ? ORDER BY next_attempt_at, id LIMIT ?";

/// Due `retry` rows and `sending` rows with an expired lease, oldest first.
pub async fn list_pending(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
    limit: u32,
) -> Result<Vec<Delivery>, StorageError> {
    let rows: Vec<DeliveryRow> = sqlx::query_as(&format!("{SELECT_DELIVERY} {PENDING_FILTER}"))
        .bind(unix_ts(now))
        .bind(i64::from(limit))
        .fetch_all(&mut *conn)
        .await
        .map_err(query_error)?;
    rows.into_iter().map(Delivery::try_from).collect()
}

/// Moves every `sending` row left after a crash to `retry`, due now, keeping
/// `parts_sent`. Call once at start-up, before the first tick; returns how many.
pub async fn recover_sending(
    conn: &mut SqliteConnection,
    now: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let ts = unix_ts(now);
    let moved = sqlx::query(
        "UPDATE deliveries SET status = 'retry', next_attempt_at = ?, last_error = ?, \
         updated_at = ? WHERE status = 'sending'",
    )
    .bind(ts)
    .bind(INTERRUPTED_CODE)
    .bind(ts)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    Ok(moved)
}

/// Claims a `retry` row, or a `sending` row with an expired lease (counted
/// as a lost attempt), with a fresh lease. The caller resumes from the
/// returned `parts_sent`. [`StorageError::NotFound`] if someone else holds it.
pub async fn start_attempt(
    conn: &mut SqliteConnection,
    id: i64,
    now: DateTime<Utc>,
) -> Result<Delivery, StorageError> {
    let ts = unix_ts(now);
    let row: Option<DeliveryRow> = sqlx::query_as(
        "UPDATE deliveries SET status = 'sending', next_attempt_at = ?, updated_at = ?, \
         attempts = attempts + CASE WHEN status = 'sending' THEN 1 ELSE 0 END, \
         last_error = CASE WHEN status = 'sending' THEN ? ELSE last_error END \
         WHERE id = ? AND (status = 'retry' OR (status = 'sending' AND next_attempt_at <= ?)) \
         RETURNING id, chat_id, slot_date, due_at, sent_at, status, attempts, \
         next_attempt_at, parts_sent, last_error, created_at, updated_at",
    )
    .bind(unix_ts(now + SENDING_LEASE))
    .bind(ts)
    .bind(INTERRUPTED_CODE)
    .bind(id)
    .bind(ts)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    row.map(Delivery::try_from)
        .transpose()?
        .ok_or(StorageError::NotFound)
}

/// Records that 0-based part `part` was sent and renews the lease. Commit
/// after each part so a retry never repeats one. A repeated or out-of-order
/// call is [`StorageError::NotFound`], not a double increment.
pub async fn record_part_sent(
    conn: &mut SqliteConnection,
    id: i64,
    part: u32,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let affected = sqlx::query(
        "UPDATE deliveries SET parts_sent = parts_sent + 1, next_attempt_at = ?, updated_at = ? \
         WHERE id = ? AND status = 'sending' AND parts_sent = ?",
    )
    .bind(unix_ts(now + SENDING_LEASE))
    .bind(unix_ts(now))
    .bind(id)
    .bind(i64::from(part))
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    expect_one(affected)
}

/// `sending` → `sent`; `last_error` is kept for diagnostics.
pub async fn mark_sent(
    conn: &mut SqliteConnection,
    id: i64,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let ts = unix_ts(now);
    let affected = sqlx::query(
        "UPDATE deliveries SET status = 'sent', sent_at = ?, next_attempt_at = NULL, \
         updated_at = ? WHERE id = ? AND status = 'sending'",
    )
    .bind(ts)
    .bind(ts)
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    expect_one(affected)
}

/// `sending` → `retry` due at `next_attempt_at`; returns the new attempt count.
pub async fn mark_retry(
    conn: &mut SqliteConnection,
    id: i64,
    next_attempt_at: DateTime<Utc>,
    code: &'static str,
    now: DateTime<Utc>,
) -> Result<u32, StorageError> {
    let attempts: Option<i64> = sqlx::query_scalar(
        "UPDATE deliveries SET status = 'retry', attempts = attempts + 1, next_attempt_at = ?, \
         last_error = ?, updated_at = ? WHERE id = ? AND status = 'sending' RETURNING attempts",
    )
    .bind(unix_ts(next_attempt_at))
    .bind(code)
    .bind(unix_ts(now))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    let attempts = attempts.ok_or(StorageError::NotFound)?;
    u32::try_from(attempts).map_err(|_| StorageError::CorruptValue {
        column: "deliveries.attempts",
    })
}

/// `sending` or `retry` → `failed` (terminal) with `last_error = code`.
pub async fn mark_failed(
    conn: &mut SqliteConnection,
    id: i64,
    code: &'static str,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let affected = sqlx::query(
        "UPDATE deliveries SET status = 'failed', attempts = attempts + 1, \
         next_attempt_at = NULL, last_error = ?, updated_at = ? \
         WHERE id = ? AND status IN ('sending','retry')",
    )
    .bind(code)
    .bind(unix_ts(now))
    .bind(id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?
    .rows_affected();
    expect_one(affected)
}

fn expect_one(affected: u64) -> Result<(), StorageError> {
    if affected == 1 {
        Ok(())
    } else {
        Err(StorageError::NotFound)
    }
}

/// Counts deliveries changed since `since`; `started_at` separates catch-up.
pub async fn count_since(
    conn: &mut SqliteConnection,
    since: DateTime<Utc>,
    started_at: DateTime<Utc>,
) -> Result<DeliveryCounts, StorageError> {
    let (sent, retry, failed, catch_up): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
           COALESCE(SUM(status = 'sent' AND sent_at >= ?1), 0), \
           COALESCE(SUM(status IN ('retry', 'sending') AND updated_at >= ?1), 0), \
           COALESCE(SUM(status = 'failed' AND updated_at >= ?1), 0), \
           COALESCE(SUM(status = 'sent' AND sent_at >= ?1 AND due_at < ?2), 0) \
         FROM deliveries",
    )
    .bind(unix_ts(since))
    .bind(unix_ts(started_at))
    .fetch_one(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(DeliveryCounts {
        sent,
        retry,
        failed,
        catch_up,
    })
}

/// Lags in seconds of deliveries sent since `since` with slots due at or
/// after `started_at`, unordered.
pub async fn lags_since(
    conn: &mut SqliteConnection,
    since: DateTime<Utc>,
    started_at: DateTime<Utc>,
) -> Result<Vec<i64>, StorageError> {
    let lags: Vec<i64> = sqlx::query_scalar(
        "SELECT sent_at - due_at FROM deliveries \
         WHERE status = 'sent' AND sent_at >= ?1 AND due_at >= ?2",
    )
    .bind(unix_ts(since))
    .bind(unix_ts(started_at))
    .fetch_all(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(lags)
}

/// Counts deliveries in `(since, until]`. Sent ones count only for slots due
/// at or after `started_at`; late means a lag over `lag_slo`.
pub async fn count_window(
    conn: &mut SqliteConnection,
    since: DateTime<Utc>,
    until: DateTime<Utc>,
    started_at: DateTime<Utc>,
    lag_slo: TimeDelta,
    chat_gone_error: &str,
) -> Result<DeliveryWindowCounts, StorageError> {
    let (failed, failed_chat_gone, sent, late): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT \
           COALESCE(SUM(status = 'failed' AND updated_at > ?1 AND updated_at <= ?2), 0), \
           COALESCE(SUM(status = 'failed' AND updated_at > ?1 AND updated_at <= ?2 \
                        AND last_error = ?5), 0), \
           COALESCE(SUM(status = 'sent' AND sent_at > ?1 AND sent_at <= ?2 AND due_at >= ?3), 0), \
           COALESCE(SUM(status = 'sent' AND sent_at > ?1 AND sent_at <= ?2 AND due_at >= ?3 \
                        AND sent_at - due_at > ?4), 0) \
         FROM deliveries",
    )
    .bind(unix_ts(since))
    .bind(unix_ts(until))
    .bind(unix_ts(started_at))
    .bind(lag_slo.num_seconds())
    .bind(chat_gone_error)
    .fetch_one(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(DeliveryWindowCounts {
        failed,
        failed_chat_gone,
        sent,
        late,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::sqlite::{SqliteStorage, WriteTx};
    use crate::storage::test_util::{db, now};
    use chrono::Duration;

    const CHAT: i64 = -1001;
    const OTHER: i64 = -1002;

    fn date(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    fn slot() -> NaiveDate {
        date("2026-03-14")
    }

    fn due() -> DateTime<Utc> {
        now() - Duration::minutes(5)
    }

    fn item(birthday_id: i64, days_before: u8) -> NewItem {
        NewItem {
            birthday_id,
            occurrence_date: date("2026-03-14"),
            days_before,
        }
    }

    async fn add_chat(conn: &mut SqliteConnection, chat_id: i64) {
        sqlx::query(
            "INSERT INTO chats (chat_id, kind, created_at, updated_at) VALUES (?, 'group', 0, 0)",
        )
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .unwrap();
    }

    /// Synthetic record "Test" on 14.03 in `chat_id`.
    async fn add_birthday(conn: &mut SqliteConnection, chat_id: i64) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) VALUES (?, 'Test', 'test', 14, 3, 'input', 0, 0, 0) \
             RETURNING id",
        )
        .bind(chat_id)
        .fetch_one(&mut *conn)
        .await
        .unwrap()
    }

    async fn setup() -> (SqliteStorage, WriteTx, i64, i64) {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        add_chat(&mut tx, CHAT).await;
        add_chat(&mut tx, OTHER).await;
        let a = add_birthday(&mut tx, CHAT).await;
        let b = add_birthday(&mut tx, CHAT).await;
        (db, tx, a, b)
    }

    async fn create_one(conn: &mut SqliteConnection, items: &[NewItem]) -> i64 {
        let outcome = create_sending(conn, CHAT, slot(), due(), items, now())
            .await
            .unwrap();
        let CreateOutcome::Created { delivery_id, .. } = outcome else {
            panic!("a delivery must be created: {outcome:?}");
        };
        delivery_id
    }

    async fn count(conn: &mut SqliteConnection, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn create_writes_sending_delivery_with_items() {
        let (_db, mut tx, a, b) = setup().await;
        let outcome = create_sending(
            &mut tx,
            CHAT,
            slot(),
            due(),
            &[item(a, 0), item(b, 0)],
            now(),
        )
        .await
        .unwrap();
        let CreateOutcome::Created {
            delivery_id,
            items: taken,
            skipped,
        } = outcome
        else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(taken, vec![item(a, 0), item(b, 0)]);
        assert_eq!(skipped, 0);

        let delivery = get(&mut tx, delivery_id).await.unwrap().unwrap();
        assert_eq!(delivery.chat_id, CHAT);
        assert_eq!(delivery.slot_date, slot());
        assert_eq!(delivery.status, DeliveryStatus::Sending);
        assert_eq!(delivery.due_at, unix_ts(due()));
        assert_eq!(delivery.sent_at, None);
        assert_eq!(delivery.attempts, 0);
        assert_eq!(delivery.parts_sent, 0);
        assert_eq!(
            delivery.next_attempt_at,
            Some(unix_ts(now() + SENDING_LEASE))
        );
        assert_eq!(delivery.last_error, None);
        assert_eq!(delivery.created_at, unix_ts(now()));

        let stored = items(&mut tx, delivery_id).await.unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].birthday_id, a);
        assert_eq!(stored[0].chat_id, CHAT);
        assert_eq!(stored[0].delivery_id, delivery_id);
        assert_eq!(stored[1].birthday_id, b);
    }

    #[tokio::test]
    async fn taken_key_is_skipped_and_never_taken_twice() {
        let (_db, mut tx, a, b) = setup().await;
        create_one(&mut tx, &[item(a, 0)]).await;
        let outcome = create_sending(
            &mut tx,
            CHAT,
            slot(),
            due(),
            &[item(a, 0), item(b, 0)],
            now(),
        )
        .await
        .unwrap();
        let CreateOutcome::Created {
            items: taken,
            skipped,
            ..
        } = outcome
        else {
            panic!("expected Created");
        };
        assert_eq!(taken, vec![item(b, 0)]);
        assert_eq!(skipped, 1);
        assert_eq!(count(&mut tx, "delivery_items").await, 2);
    }

    #[tokio::test]
    async fn all_taken_writes_no_delivery() {
        let (_db, mut tx, a, _b) = setup().await;
        create_one(&mut tx, &[item(a, 0)]).await;
        let outcome = create_sending(&mut tx, CHAT, slot(), due(), &[item(a, 0)], now())
            .await
            .unwrap();
        assert_eq!(outcome, CreateOutcome::NothingNew { skipped: 1 });
        assert_eq!(count(&mut tx, "deliveries").await, 1);
        let empty = create_sending(&mut tx, CHAT, slot(), due(), &[], now())
            .await
            .unwrap();
        assert_eq!(empty, CreateOutcome::NothingNew { skipped: 0 });
        assert_eq!(count(&mut tx, "deliveries").await, 1);
    }

    #[tokio::test]
    async fn key_includes_offset_and_occurrence() {
        let (_db, mut tx, a, _b) = setup().await;
        create_one(&mut tx, &[item(a, 0)]).await;
        // Same record, other offset and next year's occurrence: free.
        let next_year = NewItem {
            occurrence_date: date("2027-03-14"),
            ..item(a, 0)
        };
        let outcome = create_sending(
            &mut tx,
            CHAT,
            slot(),
            due(),
            &[item(a, 3), next_year],
            now(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, CreateOutcome::Created { skipped: 0, .. }));
        assert_eq!(
            taken_birthday_ids(&mut tx, CHAT, date("2026-03-14"), 0)
                .await
                .unwrap(),
            vec![a]
        );
        assert_eq!(
            taken_birthday_ids(&mut tx, CHAT, date("2026-03-14"), 7)
                .await
                .unwrap(),
            Vec::<i64>::new()
        );
    }

    #[tokio::test]
    async fn duplicate_item_in_one_call_is_taken_once() {
        let (_db, mut tx, a, _b) = setup().await;
        let outcome = create_sending(
            &mut tx,
            CHAT,
            slot(),
            due(),
            &[item(a, 0), item(a, 0)],
            now(),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, CreateOutcome::Created { skipped: 1, .. }));
        assert_eq!(count(&mut tx, "delivery_items").await, 1);
    }

    #[tokio::test]
    async fn foreign_or_missing_record_is_not_found() {
        let (_db, mut tx, _a, _b) = setup().await;
        let foreign = add_birthday(&mut tx, OTHER).await;
        let error = create_sending(&mut tx, CHAT, slot(), due(), &[item(foreign, 0)], now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotFound));
        let error = create_sending(&mut tx, CHAT, slot(), due(), &[item(999_999, 0)], now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotFound));
    }

    #[tokio::test]
    async fn rollback_leaves_nothing() {
        let (db, tx, a, _b) = setup().await;
        tx.commit().await.unwrap();
        let mut tx = db.write_tx().await.unwrap();
        create_one(&mut tx, &[item(a, 0)]).await;
        drop(tx);
        let mut conn = db.conn().await.unwrap();
        assert_eq!(count(&mut conn, "deliveries").await, 0);
        assert_eq!(count(&mut conn, "delivery_items").await, 0);
    }

    #[tokio::test]
    async fn crash_in_sending_recovers_to_retry_without_resending_parts() {
        let (db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        tx.commit().await.unwrap();
        // The first part is sent and committed on its own.
        let mut tx = db.write_tx().await.unwrap();
        record_part_sent(&mut tx, id, 0, now()).await.unwrap();
        tx.commit().await.unwrap();
        // Process dies here; restart later.
        let mut tx = db.write_tx().await.unwrap();
        let restart = now() + Duration::minutes(30);
        assert_eq!(recover_sending(&mut tx, restart).await.unwrap(), 1);
        let delivery = get(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(delivery.status, DeliveryStatus::Retry);
        assert_eq!(delivery.next_attempt_at, Some(unix_ts(restart)));
        assert_eq!(delivery.last_error.as_deref(), Some(INTERRUPTED_CODE));
        assert_eq!(delivery.attempts, 0);
        assert_eq!(delivery.parts_sent, 1);

        let pending = list_pending(&mut tx, restart, 10).await.unwrap();
        assert_eq!(pending.iter().map(|d| d.id).collect::<Vec<_>>(), vec![id]);

        let resumed = start_attempt(&mut tx, id, restart).await.unwrap();
        assert_eq!(resumed.status, DeliveryStatus::Sending);
        assert_eq!(resumed.parts_sent, 1, "resume after the sent part");
        record_part_sent(&mut tx, id, 1, restart).await.unwrap();
        mark_sent(&mut tx, id, restart).await.unwrap();
        let sent = get(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(sent.status, DeliveryStatus::Sent);
        assert_eq!(sent.parts_sent, 2);
        assert_eq!(sent.sent_at, Some(unix_ts(restart)));
        assert_eq!(sent.next_attempt_at, None);
        assert_eq!(recover_sending(&mut tx, restart).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn parts_sent_is_compare_and_set() {
        let (_db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        record_part_sent(&mut tx, id, 0, now()).await.unwrap();
        assert!(matches!(
            record_part_sent(&mut tx, id, 0, now()).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            record_part_sent(&mut tx, id, 5, now()).await,
            Err(StorageError::NotFound)
        ));
        assert_eq!(get(&mut tx, id).await.unwrap().unwrap().parts_sent, 1);
    }

    #[tokio::test]
    async fn retry_then_failed_counts_attempts() {
        let (_db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        let later = now() + Duration::seconds(35);
        assert_eq!(
            mark_retry(&mut tx, id, later, "rate_limited", now())
                .await
                .unwrap(),
            1
        );
        let delivery = get(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(delivery.status, DeliveryStatus::Retry);
        assert_eq!(delivery.next_attempt_at, Some(unix_ts(later)));
        assert_eq!(delivery.last_error.as_deref(), Some("rate_limited"));

        // Not due yet.
        assert!(list_pending(&mut tx, now(), 10).await.unwrap().is_empty());
        assert_eq!(list_pending(&mut tx, later, 10).await.unwrap().len(), 1);

        // retry → mark_retry without start_attempt is not allowed.
        assert!(matches!(
            mark_retry(&mut tx, id, later, "transient", later).await,
            Err(StorageError::NotFound)
        ));
        start_attempt(&mut tx, id, later).await.unwrap();
        assert_eq!(
            mark_retry(&mut tx, id, later, "transient", later)
                .await
                .unwrap(),
            2
        );
        mark_failed(&mut tx, id, "transient", later).await.unwrap();
        let failed = get(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(failed.status, DeliveryStatus::Failed);
        assert_eq!(failed.attempts, 3);
        assert_eq!(failed.next_attempt_at, None);
        assert!(list_pending(&mut tx, later, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn terminal_statuses_reject_transitions() {
        let (_db, mut tx, a, b) = setup().await;
        let sent = create_one(&mut tx, &[item(a, 0)]).await;
        mark_sent(&mut tx, sent, now()).await.unwrap();
        let failed = create_one(&mut tx, &[item(b, 0)]).await;
        mark_failed(&mut tx, failed, "chat_gone", now())
            .await
            .unwrap();
        for id in [sent, failed, 999_999] {
            assert!(matches!(
                mark_sent(&mut tx, id, now()).await,
                Err(StorageError::NotFound)
            ));
            assert!(matches!(
                mark_retry(&mut tx, id, now(), "transient", now()).await,
                Err(StorageError::NotFound)
            ));
            assert!(matches!(
                mark_failed(&mut tx, id, "permanent", now()).await,
                Err(StorageError::NotFound)
            ));
            assert!(matches!(
                start_attempt(&mut tx, id, now()).await,
                Err(StorageError::NotFound)
            ));
            assert!(matches!(
                record_part_sent(&mut tx, id, 0, now()).await,
                Err(StorageError::NotFound)
            ));
        }
        assert_eq!(
            get(&mut tx, sent).await.unwrap().unwrap().status,
            DeliveryStatus::Sent
        );
    }

    #[tokio::test]
    async fn pending_includes_stale_sending_and_respects_limit_and_order() {
        let (_db, mut tx, a, b) = setup().await;
        let first = create_one(&mut tx, &[item(a, 0)]).await;
        let second = create_one(&mut tx, &[item(b, 0)]).await;
        let expired = now() + SENDING_LEASE;
        let pending = list_pending(&mut tx, expired, 10).await.unwrap();
        assert_eq!(
            pending.iter().map(|d| d.id).collect::<Vec<_>>(),
            vec![first, second]
        );
        assert_eq!(list_pending(&mut tx, expired, 1).await.unwrap().len(), 1);
        assert!(list_pending(&mut tx, expired - Duration::seconds(1), 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn active_lease_blocks_second_claim_and_pending() {
        let (_db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        let soon = now() + Duration::seconds(60);
        assert!(matches!(
            start_attempt(&mut tx, id, soon).await,
            Err(StorageError::NotFound)
        ));
        assert!(list_pending(&mut tx, soon, 10).await.unwrap().is_empty());

        // A sent part renews the lease.
        record_part_sent(&mut tx, id, 0, soon).await.unwrap();
        let renewed = get(&mut tx, id).await.unwrap().unwrap();
        assert_eq!(renewed.next_attempt_at, Some(unix_ts(soon + SENDING_LEASE)));
        assert!(list_pending(&mut tx, now() + SENDING_LEASE, 10)
            .await
            .unwrap()
            .is_empty());

        // A retry claimed by start_attempt holds a lease too.
        mark_retry(&mut tx, id, soon, "transient", soon)
            .await
            .unwrap();
        start_attempt(&mut tx, id, soon).await.unwrap();
        assert!(matches!(
            start_attempt(&mut tx, id, soon).await,
            Err(StorageError::NotFound)
        ));
    }

    #[tokio::test]
    async fn unclosed_attempt_is_taken_over_after_lease_and_counted() {
        let (_db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        // The attempt was never closed (e.g. a caught panic).
        let expired = now() + SENDING_LEASE;
        let pending = list_pending(&mut tx, expired, 10).await.unwrap();
        assert_eq!(pending.iter().map(|d| d.id).collect::<Vec<_>>(), vec![id]);
        let taken = start_attempt(&mut tx, id, expired).await.unwrap();
        assert_eq!(taken.status, DeliveryStatus::Sending);
        assert_eq!(taken.attempts, 1, "the lost attempt is counted");
        assert_eq!(taken.last_error.as_deref(), Some(INTERRUPTED_CODE));
        assert_eq!(
            taken.next_attempt_at,
            Some(unix_ts(expired + SENDING_LEASE))
        );
        // A claim from `retry` does not count an extra attempt.
        assert_eq!(
            mark_retry(&mut tx, id, expired, "transient", expired)
                .await
                .unwrap(),
            2
        );
        let resumed = start_attempt(&mut tx, id, expired).await.unwrap();
        assert_eq!(resumed.attempts, 2);
        assert_eq!(resumed.last_error.as_deref(), Some("transient"));
    }

    #[tokio::test]
    async fn list_pending_uses_pending_index() {
        let (_db, mut tx, _a, _b) = setup().await;
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(&format!(
            "EXPLAIN QUERY PLAN {SELECT_DELIVERY} {PENDING_FILTER}"
        ))
        .bind(0_i64)
        .bind(10_i64)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        let detail = plan
            .iter()
            .map(|row| row.3.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        assert!(detail.contains("deliveries_pending_idx"), "{detail}");
        assert!(!detail.contains("SCAN deliveries"), "{detail}");
    }

    #[tokio::test]
    async fn create_sending_rejects_needs_review_record() {
        let (_db, mut tx, a, _b) = setup().await;
        sqlx::query(
            "UPDATE birthdays SET status = 'needs_review', review_reason = 'name_charset' \
             WHERE id = ?",
        )
        .bind(a)
        .execute(&mut *tx)
        .await
        .unwrap();
        let error = create_sending(&mut tx, CHAT, slot(), due(), &[item(a, 0)], now())
            .await
            .unwrap_err();
        assert!(matches!(error, StorageError::NotDeliverable), "{error:?}");
        assert_eq!(count(&mut tx, "delivery_items").await, 0);
    }

    #[tokio::test]
    async fn items_follow_birthday_deletion_and_chat_cascade() {
        let (_db, mut tx, a, b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0), item(b, 0)]).await;
        sqlx::query("DELETE FROM birthdays WHERE id = ?")
            .bind(a)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(items(&mut tx, id).await.unwrap().len(), 1);
        sqlx::query("DELETE FROM chats WHERE chat_id = ?")
            .bind(CHAT)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert!(get(&mut tx, id).await.unwrap().is_none());
        assert_eq!(count(&mut tx, "delivery_items").await, 0);
    }

    #[tokio::test]
    async fn debug_of_delivery_has_no_personal_data() {
        let (_db, mut tx, a, _b) = setup().await;
        let id = create_one(&mut tx, &[item(a, 0)]).await;
        let delivery = get(&mut tx, id).await.unwrap().unwrap();
        let text = format!("{delivery:?} {:?}", items(&mut tx, id).await.unwrap());
        assert!(!text.contains("Test"));
    }
}
