//! SQL of birthday records.
//!
//! User mutations count quotas with a real `COUNT(*)` inside the caller's
//! `BEGIN IMMEDIATE` transaction, so concurrent writers cannot overshoot,
//! and write exactly one `change_log` row.

use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use sqlx::SqliteConnection;

use super::change_log;
use super::error::query_error;
use crate::domain::name::name_key;
use crate::domain::{BirthdaySource, DayMonth, Limits, Note, PersonName, Username};
use crate::storage::birthdays::{
    Birthday, BirthdayEdit, BirthdayStatus, BirthdayTotals, NewBirthday, REVIEW_DATE_EMPTY,
};
use crate::storage::change_log::ChangeAction;
use crate::storage::{unix_ts, StorageError};

#[derive(sqlx::FromRow)]
struct BirthdayRow {
    id: i64,
    chat_id: i64,
    name: String,
    name_key: String,
    day: Option<i64>,
    month: Option<i64>,
    year: Option<i64>,
    source: String,
    username: Option<String>,
    notes: Option<String>,
    status: String,
    review_reason: Option<String>,
    warnings: Option<String>,
    date_set_at: i64,
    created_by: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl TryFrom<BirthdayRow> for Birthday {
    type Error = StorageError;

    fn try_from(row: BirthdayRow) -> Result<Self, Self::Error> {
        fn convert_small<T: TryFrom<i64>>(
            value: Option<i64>,
            column: &'static str,
        ) -> Result<Option<T>, StorageError> {
            value
                .map(|v| T::try_from(v).map_err(|_| StorageError::CorruptValue { column }))
                .transpose()
        }
        Ok(Self {
            id: row.id,
            chat_id: row.chat_id,
            name: PersonName::from_stored(row.name),
            name_key: row.name_key,
            day: convert_small(row.day, "birthdays.day")?,
            month: convert_small(row.month, "birthdays.month")?,
            year: convert_small(row.year, "birthdays.year")?,
            source: row.source.parse().map_err(|_| StorageError::CorruptValue {
                column: "birthdays.source",
            })?,
            username: row.username.map(Username::from_stored),
            notes: row.notes.map(Note::from_stored),
            status: row.status.parse().map_err(|_| StorageError::CorruptValue {
                column: "birthdays.status",
            })?,
            review_reason: row.review_reason,
            warnings: split_warnings(row.warnings.as_deref()),
            date_set_at: row.date_set_at,
            created_by: row.created_by,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

const COLUMNS: &str = "id, chat_id, name, name_key, day, month, year, source, username, notes, \
     status, review_reason, warnings, date_set_at, created_by, created_at, updated_at";

fn split_warnings(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("")
        .split(',')
        .filter(|code| !code.is_empty())
        .map(str::to_owned)
        .collect()
}

fn join_warnings<S: AsRef<str>>(codes: &[S]) -> Option<String> {
    if codes.is_empty() {
        None
    } else {
        Some(
            codes
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<&str>>()
                .join(","),
        )
    }
}

fn status_for(review_reason: Option<&str>) -> BirthdayStatus {
    if review_reason.is_some() {
        BirthdayStatus::NeedsReview
    } else {
        BirthdayStatus::Ok
    }
}

/// Inserts a record without quota checks or a journal row; for importers.
pub async fn insert(
    conn: &mut SqliteConnection,
    chat_id: i64,
    new: &NewBirthday,
    now: DateTime<Utc>,
) -> Result<i64, StorageError> {
    let ts = unix_ts(now);
    let result = sqlx::query(
        "INSERT INTO birthdays (chat_id, name, name_key, day, month, year, source, username, \
         notes, status, review_reason, warnings, date_set_at, created_by, created_at, \
         updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(chat_id)
    .bind(new.name.as_str())
    .bind(new.name.key())
    .bind(new.day_month.map(|dm| i64::from(dm.day())))
    .bind(new.day_month.map(|dm| i64::from(dm.month())))
    .bind(new.year.map(i64::from))
    .bind(new.source.as_str())
    .bind(new.username.as_ref().map(Username::as_str))
    .bind(new.notes.as_ref().map(Note::as_str))
    .bind(status_for(new.review_reason).as_str())
    .bind(new.review_reason)
    .bind(join_warnings(&new.warnings))
    .bind(new.date_set_at)
    .bind(new.created_by)
    .bind(ts)
    .bind(ts)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;
    Ok(result.last_insert_rowid())
}

/// Checks the quotas for one more record; call it inside the write
/// transaction. The hourly limit (input only) counts journal rows, so
/// deleting records does not free it.
async fn check_add_quota(
    conn: &mut SqliteConnection,
    chat_id: i64,
    source: BirthdaySource,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let current = count_by_chat(conn, chat_id).await?;
    let last_hour = match source {
        BirthdaySource::Input => {
            count_created_since(conn, chat_id, now - Duration::hours(1)).await?
        }
        BirthdaySource::File | BirthdaySource::Legacy => 0,
    };
    limits
        .check_add(current, last_hour, source)
        .map_err(StorageError::Quota)
}

/// Adds a manually entered record under the quotas and journals it; returns
/// the id. The chat row must exist. File imports must use [`insert`]: every
/// `add` row counts toward the hourly limit.
pub async fn create(
    conn: &mut SqliteConnection,
    chat_id: i64,
    actor_user_id: Option<i64>,
    new: &NewBirthday,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Result<i64, StorageError> {
    check_add_quota(conn, chat_id, new.source, limits, now).await?;
    let id = insert(conn, chat_id, new, now).await?;
    change_log::record(
        conn,
        chat_id,
        actor_user_id,
        ChangeAction::Add,
        Some(id),
        now,
    )
    .await?;
    Ok(id)
}

/// Applies one edit, journals it and returns the updated record.
///
/// Codes the edited field resolves are cleared; a cleared record becomes
/// `ok` (or [`REVIEW_DATE_EMPTY`] without a date). A new date or becoming
/// `ok` sets `date_set_at = now`, so passed slots get no reminder.
pub async fn update(
    conn: &mut SqliteConnection,
    chat_id: i64,
    id: i64,
    edit: &BirthdayEdit,
    actor_user_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Birthday, StorageError> {
    let mut record = get(conn, chat_id, id)
        .await?
        .ok_or(StorageError::NotFound)?;
    let was_ok = record.status == BirthdayStatus::Ok;
    let ts = unix_ts(now);
    match edit {
        BirthdayEdit::Name(name) => {
            record.name_key = name.key();
            record.name = name.clone();
        }
        BirthdayEdit::Date(date) => {
            let dm = date.day_month();
            record.day = Some(dm.day());
            record.month = Some(dm.month());
            record.year = date.year();
            record.date_set_at = ts;
        }
        BirthdayEdit::Year(year) => record.year = *year,
        BirthdayEdit::Username(username) => record.username = username.clone(),
    }
    let prefixes = edit.resolved_prefixes();
    let resolved = |code: &str| prefixes.iter().any(|prefix| code.starts_with(prefix));
    record.warnings.retain(|code| !resolved(code));
    if record.review_reason.as_deref().is_some_and(resolved) {
        record.review_reason = None;
    }
    if record.review_reason.is_none() && (record.day.is_none() || record.month.is_none()) {
        record.review_reason = Some(REVIEW_DATE_EMPTY.to_owned());
    }
    record.status = status_for(record.review_reason.as_deref());
    if !was_ok && record.status == BirthdayStatus::Ok {
        record.date_set_at = ts;
    }
    record.updated_at = ts;

    sqlx::query(
        "UPDATE birthdays SET name = ?, name_key = ?, day = ?, month = ?, year = ?, \
         username = ?, notes = ?, status = ?, review_reason = ?, warnings = ?, \
         date_set_at = ?, updated_at = ? WHERE id = ? AND chat_id = ?",
    )
    .bind(record.name.as_str())
    .bind(&record.name_key)
    .bind(record.day.map(i64::from))
    .bind(record.month.map(i64::from))
    .bind(record.year.map(i64::from))
    .bind(record.username.as_ref().map(Username::as_str))
    .bind(record.notes.as_ref().map(Note::as_str))
    .bind(record.status.as_str())
    .bind(record.review_reason.as_deref())
    .bind(join_warnings(&record.warnings))
    .bind(record.date_set_at)
    .bind(record.updated_at)
    .bind(id)
    .bind(chat_id)
    .execute(&mut *conn)
    .await
    .map_err(query_error)?;
    change_log::record(
        conn,
        chat_id,
        actor_user_id,
        ChangeAction::Edit,
        Some(id),
        now,
    )
    .await?;
    Ok(record)
}

/// Deletes a record of the chat and journals it; a missing record is
/// [`StorageError::NotFound`].
pub async fn delete(
    conn: &mut SqliteConnection,
    chat_id: i64,
    id: i64,
    actor_user_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<(), StorageError> {
    let deleted = sqlx::query("DELETE FROM birthdays WHERE id = ? AND chat_id = ?")
        .bind(id)
        .bind(chat_id)
        .execute(&mut *conn)
        .await
        .map_err(query_error)?
        .rows_affected();
    if deleted == 0 {
        return Err(StorageError::NotFound);
    }
    change_log::record(
        conn,
        chat_id,
        actor_user_id,
        ChangeAction::Delete,
        Some(id),
        now,
    )
    .await?;
    Ok(())
}

/// Reads one record of the chat.
pub async fn get(
    conn: &mut SqliteConnection,
    chat_id: i64,
    id: i64,
) -> Result<Option<Birthday>, StorageError> {
    let row: Option<BirthdayRow> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM birthdays WHERE id = ? AND chat_id = ?"
    ))
    .bind(id)
    .bind(chat_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(query_error)?;
    row.map(Birthday::try_from).transpose()
}

async fn fetch_all<'q>(
    query: sqlx::query::QueryAs<'q, sqlx::Sqlite, BirthdayRow, sqlx::sqlite::SqliteArguments<'q>>,
    conn: &mut SqliteConnection,
) -> Result<Vec<Birthday>, StorageError> {
    let rows = query.fetch_all(&mut *conn).await.map_err(query_error)?;
    rows.into_iter().map(Birthday::try_from).collect()
}

/// One page of the chat's `ok` records, nearest first from the chat-local
/// `today` (inclusive), then by `name_key` and id.
pub async fn list_page(
    conn: &mut SqliteConnection,
    chat_id: i64,
    today: NaiveDate,
    offset: u32,
    limit: u32,
) -> Result<Vec<Birthday>, StorageError> {
    let today_md = i64::from(today.month() * 100 + today.day());
    let sql = format!(
        "SELECT {COLUMNS} FROM birthdays WHERE chat_id = ? AND status = 'ok' \
         ORDER BY ((month * 100 + day) - ? + 1300) % 1300, name_key, id LIMIT ? OFFSET ?"
    );
    let query = sqlx::query_as(&sql)
        .bind(chat_id)
        .bind(today_md)
        .bind(i64::from(limit))
        .bind(i64::from(offset));
    fetch_all(query, conn).await
}

/// The chat's `needs_review` records by id.
pub async fn list_needs_review(
    conn: &mut SqliteConnection,
    chat_id: i64,
    offset: u32,
    limit: u32,
) -> Result<Vec<Birthday>, StorageError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM birthdays WHERE chat_id = ? AND status = 'needs_review' \
         ORDER BY id LIMIT ? OFFSET ?"
    );
    let query = sqlx::query_as(&sql)
        .bind(chat_id)
        .bind(i64::from(limit))
        .bind(i64::from(offset));
    fetch_all(query, conn).await
}

/// The chat's `ok` records on this day and month; the caller filters by
/// `date_set_at`.
pub async fn due_for_date(
    conn: &mut SqliteConnection,
    chat_id: i64,
    month: u8,
    day: u8,
) -> Result<Vec<Birthday>, StorageError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM birthdays WHERE chat_id = ? AND status = 'ok' \
         AND month = ? AND day = ? ORDER BY name_key, id"
    );
    let query = sqlx::query_as(&sql)
        .bind(chat_id)
        .bind(i64::from(month))
        .bind(i64::from(day));
    fetch_all(query, conn).await
}

/// The chat's `ok` records on 29 February.
pub async fn due_feb29(
    conn: &mut SqliteConnection,
    chat_id: i64,
) -> Result<Vec<Birthday>, StorageError> {
    due_for_date(conn, chat_id, 2, 29).await
}

/// Escapes `%`, `_` and `\` for `LIKE … ESCAPE '\'`.
fn escape_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Searches the chat's records by a literal substring of the name or
/// username (leading `@` ignored); a blank query or bare `@` finds nothing.
pub async fn search(
    conn: &mut SqliteConnection,
    chat_id: i64,
    query: &str,
    limit: u32,
    offset: u32,
) -> Result<Vec<Birthday>, StorageError> {
    let key = name_key(query);
    if key.is_empty() {
        return Ok(Vec::new());
    }
    let name_pattern = format!("%{}%", escape_like(&key));
    let user = key.strip_prefix('@').unwrap_or(&key);
    if user.is_empty() {
        // A bare `@` would match every username; names cannot contain `@`.
        return Ok(Vec::new());
    }
    let user_pattern = format!("%{}%", escape_like(user));
    let sql = format!(
        "SELECT {COLUMNS} FROM birthdays WHERE chat_id = ? \
         AND (name_key LIKE ? ESCAPE '\\' OR username LIKE ? ESCAPE '\\') \
         ORDER BY name_key, id LIMIT ? OFFSET ?"
    );
    let query = sqlx::query_as(&sql)
        .bind(chat_id)
        .bind(name_pattern)
        .bind(user_pattern)
        .bind(i64::from(limit))
        .bind(i64::from(offset));
    fetch_all(query, conn).await
}

/// Records of the chat with the same `name_key`, day and month.
pub async fn find_probable_duplicates(
    conn: &mut SqliteConnection,
    chat_id: i64,
    name: &PersonName,
    day_month: DayMonth,
) -> Result<Vec<Birthday>, StorageError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM birthdays WHERE chat_id = ? AND name_key = ? \
         AND month = ? AND day = ? ORDER BY id"
    );
    let query = sqlx::query_as(&sql)
        .bind(chat_id)
        .bind(name.key())
        .bind(i64::from(day_month.month()))
        .bind(i64::from(day_month.day()));
    fetch_all(query, conn).await
}

async fn count_rows(
    conn: &mut SqliteConnection,
    sql: &'static str,
    chat_id: i64,
    extra: Option<i64>,
) -> Result<u64, StorageError> {
    let mut query = sqlx::query_scalar::<_, i64>(sql).bind(chat_id);
    if let Some(value) = extra {
        query = query.bind(value);
    }
    let value = query.fetch_one(&mut *conn).await.map_err(query_error)?;
    u64::try_from(value).map_err(|_| StorageError::CorruptValue {
        column: "birthdays.count",
    })
}

/// Number of records in the chat, all statuses and sources.
pub async fn count_by_chat(conn: &mut SqliteConnection, chat_id: i64) -> Result<u64, StorageError> {
    count_rows(
        conn,
        "SELECT COUNT(*) FROM birthdays WHERE chat_id = ?",
        chat_id,
        None,
    )
    .await
}

/// Number of `needs_review` records in the chat.
pub async fn count_needs_review(
    conn: &mut SqliteConnection,
    chat_id: i64,
) -> Result<u64, StorageError> {
    count_rows(
        conn,
        "SELECT COUNT(*) FROM birthdays WHERE chat_id = ? AND status = 'needs_review'",
        chat_id,
        None,
    )
    .await
}

/// Number of `ok` records in the chat.
pub async fn count_ok(conn: &mut SqliteConnection, chat_id: i64) -> Result<u64, StorageError> {
    count_rows(
        conn,
        "SELECT COUNT(*) FROM birthdays WHERE chat_id = ? AND status = 'ok'",
        chat_id,
        None,
    )
    .await
}

/// Manual additions in the chat since `since`, counted from `add` journal
/// rows so a deleted record still uses its slot. `/forget` resets it along
/// with the records.
async fn count_created_since(
    conn: &mut SqliteConnection,
    chat_id: i64,
    since: DateTime<Utc>,
) -> Result<u64, StorageError> {
    count_rows(
        conn,
        "SELECT COUNT(*) FROM change_log WHERE chat_id = ? AND action = 'add' AND ts >= ?",
        chat_id,
        Some(unix_ts(since)),
    )
    .await
}

/// Counts the records of every chat.
pub async fn count_totals(conn: &mut SqliteConnection) -> Result<BirthdayTotals, StorageError> {
    let (total, needs_review): (i64, i64) =
        sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(status = 'needs_review'), 0) FROM birthdays")
            .fetch_one(&mut *conn)
            .await
            .map_err(query_error)?;
    Ok(BirthdayTotals {
        total,
        needs_review,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::BirthDate;
    use crate::domain::QuotaError;
    use crate::error::{AppError, UserError};
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::sqlite::chats::ensure_chat;
    use crate::storage::sqlite::{SqliteStorage, WriteTx};
    use crate::storage::test_util::{db, now};
    use crate::storage::ConstraintKind;

    const CHAT: i64 = -1001;
    const OTHER: i64 = -1002;
    const ACTOR: Option<i64> = Some(111);

    fn name(text: &str) -> PersonName {
        PersonName::parse(text).unwrap()
    }

    fn dm(day: u32, month: u32) -> DayMonth {
        DayMonth::new(day, month).unwrap()
    }

    fn input(text: &str, day: u32, month: u32) -> NewBirthday {
        NewBirthday::from_input(
            name(text),
            BirthDate::new(dm(day, month), None, 2026).unwrap(),
            None,
            None,
            BirthdaySource::Input,
            ACTOR,
            now(),
        )
    }

    fn with_source(mut new: NewBirthday, source: BirthdaySource) -> NewBirthday {
        new.source = source;
        new
    }

    fn needs_review(text: &str, reason: &'static str) -> NewBirthday {
        NewBirthday {
            name: PersonName::from_stored(text.to_owned()),
            day_month: None,
            year: None,
            username: None,
            notes: None,
            source: BirthdaySource::Legacy,
            review_reason: Some(reason),
            warnings: Vec::new(),
            date_set_at: 0,
            created_by: None,
        }
    }

    async fn chats(db: &SqliteStorage) -> WriteTx {
        let mut tx = db.write_tx().await.unwrap();
        for chat in [CHAT, OTHER] {
            ensure_chat(
                &mut tx,
                chat,
                ChatKind::Supergroup,
                None,
                &ChatDefaults::default(),
                now(),
            )
            .await
            .unwrap();
        }
        tx
    }

    async fn journal(conn: &mut SqliteConnection) -> Vec<(String, Option<i64>)> {
        sqlx::query_as("SELECT action, entity_id FROM change_log ORDER BY id")
            .fetch_all(conn)
            .await
            .unwrap()
    }

    fn ids(records: &[Birthday]) -> Vec<i64> {
        records.iter().map(|b| b.id).collect()
    }

    fn names(records: &[Birthday]) -> Vec<&str> {
        records.iter().map(|b| b.name.as_str()).collect()
    }

    #[tokio::test]
    async fn add_without_start_creates_chat_in_same_transaction() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        // No /start: the chat row is created lazily together with the record.
        ensure_chat(
            &mut tx,
            55,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let id = create(
            &mut tx,
            55,
            ACTOR,
            &input("Anna", 1, 2),
            &Limits::default(),
            now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        let record = get(&mut conn, 55, id).await.unwrap().unwrap();
        assert_eq!(record.name.as_str(), "Anna");
        assert_eq!(record.status, BirthdayStatus::Ok);
        assert_eq!(record.source, BirthdaySource::Input);
        assert_eq!(record.date_set_at, unix_ts(now()));
        assert_eq!(record.created_by, ACTOR);
    }

    #[tokio::test]
    async fn record_without_chat_row_is_internal_fk_error() {
        let db = db().await;
        let mut tx = db.write_tx().await.unwrap();
        let error = create(
            &mut tx,
            77,
            ACTOR,
            &input("Anna", 1, 2),
            &Limits::default(),
            now(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(ConstraintKind::ForeignKey)
        );
        let app = AppError::from_storage(error);
        assert!(
            matches!(app, AppError::Internal(_)),
            "must not look like a duplicate: {app:?}"
        );
    }

    #[tokio::test]
    async fn each_mutation_writes_exactly_one_journal_row() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let id = create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 2), &limits, now())
            .await
            .unwrap();
        assert_eq!(journal(&mut tx).await, [("add".to_owned(), Some(id))]);

        update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Year(Some(1990)),
            ACTOR,
            now(),
        )
        .await
        .unwrap();
        assert_eq!(journal(&mut tx).await.len(), 2);

        delete(&mut tx, CHAT, id, ACTOR, now()).await.unwrap();
        assert_eq!(
            journal(&mut tx).await,
            [
                ("add".to_owned(), Some(id)),
                ("edit".to_owned(), Some(id)),
                ("delete".to_owned(), Some(id)),
            ]
        );
        let actors: Vec<Option<i64>> = sqlx::query_scalar("SELECT actor_user_id FROM change_log")
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        assert!(actors.iter().all(|a| *a == ACTOR));
        // `insert` (importers) writes no journal row.
        insert(&mut tx, CHAT, &input("Boris", 2, 3), now())
            .await
            .unwrap();
        assert_eq!(journal(&mut tx).await.len(), 3);
    }

    #[tokio::test]
    async fn rollback_removes_record_and_journal_row_together() {
        let db = db().await;
        let tx = chats(&db).await;
        tx.commit().await.unwrap();
        let mut tx = db.write_tx().await.unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Anna", 1, 2),
            &Limits::default(),
            now(),
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        let mut conn = db.conn().await.unwrap();
        assert_eq!(count_by_chat(&mut conn, CHAT).await.unwrap(), 0);
        assert!(journal(&mut conn).await.is_empty());
    }

    #[tokio::test]
    async fn rejected_operations_write_no_journal_row() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits {
            max_birthdays_per_chat: 1,
            ..Limits::default()
        };
        create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 2), &limits, now())
            .await
            .unwrap();
        let error = create(&mut tx, CHAT, ACTOR, &input("Boris", 1, 2), &limits, now())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Quota(QuotaError::ChatFull { max: 1 })
        ));
        assert!(matches!(
            delete(&mut tx, CHAT, 9999, ACTOR, now()).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            update(&mut tx, CHAT, 9999, &BirthdayEdit::Year(None), ACTOR, now()).await,
            Err(StorageError::NotFound)
        ));
        assert_eq!(journal(&mut tx).await.len(), 1);
    }

    #[tokio::test]
    async fn chat_quota_boundary_500_and_501() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        for i in 0..499 {
            insert(
                &mut tx,
                CHAT,
                &with_source(input(&format!("N{i}"), 1, 1), BirthdaySource::File),
                now(),
            )
            .await
            .unwrap();
        }
        // 500th record is accepted, 501st is rejected.
        create(&mut tx, CHAT, ACTOR, &input("Last", 1, 1), &limits, now())
            .await
            .unwrap();
        let error = create(&mut tx, CHAT, ACTOR, &input("Extra", 1, 1), &limits, now())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Quota(QuotaError::ChatFull { max: 500 })
        ));
        assert!(matches!(
            AppError::from_storage(error),
            AppError::User(UserError::LimitReached { limit: 500 })
        ));
        assert_eq!(count_by_chat(&mut tx, CHAT).await.unwrap(), 500);
        // The other chat is not affected.
        create(&mut tx, OTHER, ACTOR, &input("Anna", 1, 1), &limits, now())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn hourly_limit_100_and_101_for_input_only() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        // Additions older than one hour do not count.
        let old = now() - Duration::minutes(61);
        create(&mut tx, CHAT, ACTOR, &input("Old", 1, 1), &limits, old)
            .await
            .unwrap();
        // File and legacy records do not count either.
        insert(
            &mut tx,
            CHAT,
            &with_source(input("F", 1, 1), BirthdaySource::File),
            now(),
        )
        .await
        .unwrap();
        insert(
            &mut tx,
            CHAT,
            &with_source(input("L", 1, 1), BirthdaySource::Legacy),
            now(),
        )
        .await
        .unwrap();
        for i in 0..100 {
            create(
                &mut tx,
                CHAT,
                ACTOR,
                &input(&format!("N{i}"), 1, 1),
                &limits,
                now(),
            )
            .await
            .unwrap();
        }
        assert_eq!(
            count_created_since(&mut tx, CHAT, now() - Duration::hours(1))
                .await
                .unwrap(),
            100
        );
        let error = create(&mut tx, CHAT, ACTOR, &input("N100", 1, 1), &limits, now())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Quota(QuotaError::HourlyLimit { max: 100 })
        ));
        // A confirmed file import is not limited by the hourly quota.
        check_add_quota(&mut tx, CHAT, BirthdaySource::File, &limits, now())
            .await
            .unwrap();
        // An hour later input is allowed again.
        check_add_quota(
            &mut tx,
            CHAT,
            BirthdaySource::Input,
            &limits,
            now() + Duration::minutes(61),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn legacy_chat_over_quota_keeps_records_and_blocks_new() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits {
            max_birthdays_per_chat: 5,
            ..Limits::default()
        };
        for i in 0..7 {
            let new = with_source(input(&format!("L{i}"), 1, 1), BirthdaySource::Legacy);
            check_add_quota(&mut tx, CHAT, BirthdaySource::Legacy, &limits, now())
                .await
                .unwrap();
            insert(&mut tx, CHAT, &new, now()).await.unwrap();
        }
        assert_eq!(count_by_chat(&mut tx, CHAT).await.unwrap(), 7);
        let error = create(&mut tx, CHAT, ACTOR, &input("New", 1, 1), &limits, now())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Quota(QuotaError::ChatFull { max: 5 })
        ));
    }

    #[tokio::test]
    async fn delete_and_edit_by_id_only_within_chat() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let a = create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 2), &limits, now())
            .await
            .unwrap();
        let b = create(&mut tx, CHAT, ACTOR, &input("Boris", 3, 4), &limits, now())
            .await
            .unwrap();
        // Another chat cannot touch the record.
        assert!(matches!(
            delete(&mut tx, OTHER, a, ACTOR, now()).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            update(
                &mut tx,
                OTHER,
                a,
                &BirthdayEdit::Name(name("X")),
                ACTOR,
                now()
            )
            .await,
            Err(StorageError::NotFound)
        ));
        assert!(get(&mut tx, OTHER, a).await.unwrap().is_none());
        // Deleting by id removes exactly the chosen record.
        delete(&mut tx, CHAT, b, ACTOR, now()).await.unwrap();
        let left = list_page(&mut tx, CHAT, now().date_naive(), 0, 10)
            .await
            .unwrap();
        assert_eq!(ids(&left), [a]);
        // A stale button for a deleted record: not found, nothing changes.
        assert!(matches!(
            delete(&mut tx, CHAT, b, ACTOR, now()).await,
            Err(StorageError::NotFound)
        ));
    }

    #[tokio::test]
    async fn edit_date_sets_date_set_at_and_keeps_other_fields() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let mut new = input("Anna", 1, 2);
        new.username = Some(Username::parse("anna_user").unwrap());
        new.notes = Some(Note::parse("note").unwrap());
        let id = create(&mut tx, CHAT, ACTOR, &new, &Limits::default(), now())
            .await
            .unwrap();
        let later = now() + Duration::hours(2);
        let date = BirthDate::new(dm(29, 2), Some(2000), 2026).unwrap();
        let updated = update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Date(date),
            Some(222),
            later,
        )
        .await
        .unwrap();
        assert_eq!(
            (updated.day, updated.month, updated.year),
            (Some(29), Some(2), Some(2000))
        );
        assert_eq!(updated.date_set_at, unix_ts(later));
        assert_eq!(updated.updated_at, unix_ts(later));
        assert_eq!(updated.created_at, unix_ts(now()));
        assert_eq!(updated.name.as_str(), "Anna");
        assert_eq!(
            updated.username.as_ref().map(Username::as_str),
            Some("anna_user")
        );
        assert_eq!(updated.notes.as_ref().map(Note::as_str), Some("note"));
        assert_eq!(get(&mut tx, CHAT, id).await.unwrap().unwrap(), updated);

        // Name, username and note edits do not move date_set_at.
        let renamed = update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Name(name("Anna  Maria")),
            ACTOR,
            now() + Duration::hours(3),
        )
        .await
        .unwrap();
        assert_eq!(renamed.name_key, "anna maria");
        assert_eq!(renamed.date_set_at, unix_ts(later));
        let cleared = update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Username(None),
            ACTOR,
            now(),
        )
        .await
        .unwrap();
        assert_eq!(cleared.username, None);
        assert_eq!(cleared.year, Some(2000));
    }

    #[tokio::test]
    async fn fixing_needs_review_record_makes_it_ok() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let id = insert(&mut tx, CHAT, &needs_review("Zyx", "date_invalid"), now())
            .await
            .unwrap();
        let record = get(&mut tx, CHAT, id).await.unwrap().unwrap();
        assert_eq!(record.status, BirthdayStatus::NeedsReview);
        assert_eq!(record.date_set_at, 0);

        // A name edit does not resolve a date problem.
        let still = update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Name(name("Zyx Abc")),
            ACTOR,
            now(),
        )
        .await
        .unwrap();
        assert_eq!(still.status, BirthdayStatus::NeedsReview);
        assert_eq!(still.review_reason.as_deref(), Some("date_invalid"));

        let later = now() + Duration::minutes(1);
        let date = BirthDate::new(dm(5, 6), None, 2026).unwrap();
        let fixed = update(&mut tx, CHAT, id, &BirthdayEdit::Date(date), ACTOR, later)
            .await
            .unwrap();
        assert_eq!(fixed.status, BirthdayStatus::Ok);
        assert_eq!(fixed.review_reason, None);
        assert_eq!(fixed.date_set_at, unix_ts(later));
    }

    #[tokio::test]
    async fn name_fix_without_date_keeps_record_in_review() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let mut new = needs_review("", "name_empty");
        new.warnings = vec!["name_long", "username_invalid"];
        new.name = PersonName::from_stored("?".to_owned());
        let id = insert(&mut tx, CHAT, &new, now()).await.unwrap();
        let record = get(&mut tx, CHAT, id).await.unwrap().unwrap();
        assert_eq!(record.warnings, ["name_long", "username_invalid"]);
        let fixed = update(
            &mut tx,
            CHAT,
            id,
            &BirthdayEdit::Name(name("Anna")),
            ACTOR,
            now(),
        )
        .await
        .unwrap();
        assert_eq!(fixed.status, BirthdayStatus::NeedsReview);
        assert_eq!(fixed.review_reason.as_deref(), Some(REVIEW_DATE_EMPTY));
        assert_eq!(fixed.warnings, ["username_invalid"]);
    }

    #[tokio::test]
    async fn identical_records_are_allowed() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let a = create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 2), &limits, now())
            .await
            .unwrap();
        let b = create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 2), &limits, now())
            .await
            .unwrap();
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn probable_duplicates_by_name_key_day_and_month() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let same = create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Иван  Иванов", 15, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Иван Иванов", 16, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Иван Петров", 15, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            OTHER,
            ACTOR,
            &input("Иван Иванов", 15, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        let found = find_probable_duplicates(&mut tx, CHAT, &name("иван ИВАНОВ"), dm(15, 3))
            .await
            .unwrap();
        assert_eq!(ids(&found), [same]);
    }

    #[tokio::test]
    async fn list_page_sorts_nearest_first_and_narrows() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        // today = 2026-03-14
        for (n, d, m) in [
            ("Before", 13, 3),
            ("Today", 14, 3),
            ("Next", 15, 3),
            ("NewYear", 1, 1),
            ("Dec", 31, 12),
            ("Bob", 20, 3),
            ("alice", 20, 3),
        ] {
            create(&mut tx, CHAT, ACTOR, &input(n, d, m), &limits, now())
                .await
                .unwrap();
        }
        insert(
            &mut tx,
            CHAT,
            &needs_review("Broken", "date_invalid"),
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            OTHER,
            ACTOR,
            &input("Other", 14, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 3, 14).unwrap();
        let page = list_page(&mut tx, CHAT, today, 0, 100).await.unwrap();
        assert_eq!(
            names(&page),
            ["Today", "Next", "alice", "Bob", "Dec", "NewYear", "Before"]
        );
        // Pagination is a stable slice of the same order.
        let first = list_page(&mut tx, CHAT, today, 0, 3).await.unwrap();
        let second = list_page(&mut tx, CHAT, today, 3, 3).await.unwrap();
        let third = list_page(&mut tx, CHAT, today, 6, 3).await.unwrap();
        assert_eq!(names(&first), ["Today", "Next", "alice"]);
        assert_eq!(names(&second), ["Bob", "Dec", "NewYear"]);
        assert_eq!(names(&third), ["Before"]);
        assert_eq!(count_ok(&mut tx, CHAT).await.unwrap(), 7);
        assert_eq!(count_by_chat(&mut tx, CHAT).await.unwrap(), 8);
    }

    #[tokio::test]
    async fn ties_are_ordered_by_name_key_then_id() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let first = create(&mut tx, CHAT, ACTOR, &input("Same", 1, 5), &limits, now())
            .await
            .unwrap();
        let second = create(&mut tx, CHAT, ACTOR, &input("same", 1, 5), &limits, now())
            .await
            .unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 3, 14).unwrap();
        let page = list_page(&mut tx, CHAT, today, 0, 10).await.unwrap();
        assert_eq!(ids(&page), [first, second]);
    }

    #[tokio::test]
    async fn needs_review_list_and_count_narrow() {
        let db = db().await;
        let mut tx = chats(&db).await;
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Ok", 1, 1),
            &Limits::default(),
            now(),
        )
        .await
        .unwrap();
        let a = insert(&mut tx, CHAT, &needs_review("A", "date_invalid"), now())
            .await
            .unwrap();
        let b = insert(&mut tx, CHAT, &needs_review("B", "date_empty"), now())
            .await
            .unwrap();
        insert(&mut tx, OTHER, &needs_review("C", "date_empty"), now())
            .await
            .unwrap();
        let list = list_needs_review(&mut tx, CHAT, 0, 10).await.unwrap();
        assert_eq!(ids(&list), [a, b]);
        assert_eq!(
            ids(&list_needs_review(&mut tx, CHAT, 1, 10).await.unwrap()),
            [b]
        );
        assert_eq!(count_needs_review(&mut tx, CHAT).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn due_for_date_narrows_by_chat_date_and_status() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let hit = create(&mut tx, CHAT, ACTOR, &input("Hit", 15, 3), &limits, now())
            .await
            .unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("WrongDay", 16, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("WrongMonth", 15, 4),
            &limits,
            now(),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            OTHER,
            ACTOR,
            &input("OtherChat", 15, 3),
            &limits,
            now(),
        )
        .await
        .unwrap();
        // needs_review with a date is not due.
        let mut review = needs_review("Review", "name_charset");
        review.day_month = Some(dm(15, 3));
        insert(&mut tx, CHAT, &review, now()).await.unwrap();
        let due = due_for_date(&mut tx, CHAT, 3, 15).await.unwrap();
        assert_eq!(ids(&due), [hit]);
    }

    #[tokio::test]
    async fn due_feb29_returns_only_feb29_records() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let leap = create(&mut tx, CHAT, ACTOR, &input("Leap", 29, 2), &limits, now())
            .await
            .unwrap();
        create(&mut tx, CHAT, ACTOR, &input("Feb28", 28, 2), &limits, now())
            .await
            .unwrap();
        create(&mut tx, CHAT, ACTOR, &input("Mar1", 1, 3), &limits, now())
            .await
            .unwrap();
        create(&mut tx, OTHER, ACTOR, &input("Leap", 29, 2), &limits, now())
            .await
            .unwrap();
        let due = due_feb29(&mut tx, CHAT).await.unwrap();
        assert_eq!(ids(&due), [leap]);
    }

    #[tokio::test]
    async fn search_by_name_and_username_narrows() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let ivan = create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("Иван Петров", 1, 1),
            &limits,
            now(),
        )
        .await
        .unwrap();
        let mut with_user = input("Maria", 2, 2);
        with_user.username = Some(Username::parse("Petrova_M").unwrap());
        let maria = create(&mut tx, CHAT, ACTOR, &with_user, &limits, now())
            .await
            .unwrap();
        create(&mut tx, CHAT, ACTOR, &input("Anna", 3, 3), &limits, now())
            .await
            .unwrap();
        create(
            &mut tx,
            OTHER,
            ACTOR,
            &input("Иван Петров", 1, 1),
            &limits,
            now(),
        )
        .await
        .unwrap();

        assert_eq!(
            ids(&search(&mut tx, CHAT, "ПЕТР", 10, 0).await.unwrap()),
            [ivan]
        );
        assert_eq!(
            ids(&search(&mut tx, CHAT, "petrova", 10, 0).await.unwrap()),
            [maria]
        );
        assert_eq!(
            ids(&search(&mut tx, CHAT, "@petrova_m", 10, 0).await.unwrap()),
            [maria]
        );
        assert_eq!(
            ids(&search(&mut tx, CHAT, "  иван   петров ", 10, 0)
                .await
                .unwrap()),
            [ivan]
        );
        assert!(search(&mut tx, CHAT, "nobody", 10, 0)
            .await
            .unwrap()
            .is_empty());
        assert!(search(&mut tx, CHAT, "   ", 10, 0)
            .await
            .unwrap()
            .is_empty());
        // A bare `@` is blank too, not "any username".
        assert!(search(&mut tx, CHAT, "@", 10, 0).await.unwrap().is_empty());
        assert!(search(&mut tx, CHAT, " @ ", 10, 0)
            .await
            .unwrap()
            .is_empty());
        let both = search(&mut tx, CHAT, "a", 10, 0).await.unwrap();
        assert_eq!(names(&both), ["Anna", "Maria"]);
        assert_eq!(
            names(&search(&mut tx, CHAT, "a", 1, 1).await.unwrap()),
            ["Maria"]
        );
    }

    #[tokio::test]
    async fn search_wildcards_match_literally() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        create(&mut tx, CHAT, ACTOR, &input("Anna", 1, 1), &limits, now())
            .await
            .unwrap();
        let mut user = input("Boris", 1, 1);
        user.username = Some(Username::parse("bo_ris").unwrap());
        let boris = create(&mut tx, CHAT, ACTOR, &user, &limits, now())
            .await
            .unwrap();
        assert!(search(&mut tx, CHAT, "%", 10, 0).await.unwrap().is_empty());
        assert!(search(&mut tx, CHAT, "\\", 10, 0).await.unwrap().is_empty());
        assert_eq!(
            ids(&search(&mut tx, CHAT, "_", 10, 0).await.unwrap()),
            [boris]
        );
        assert_eq!(escape_like("a%b_c\\"), "a\\%b\\_c\\\\");
    }

    #[tokio::test]
    async fn count_created_since_narrows_by_time_source_and_chat() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        let a = create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("A", 1, 1),
            &limits,
            now() - Duration::minutes(30),
        )
        .await
        .unwrap();
        create(
            &mut tx,
            CHAT,
            ACTOR,
            &input("B", 1, 1),
            &limits,
            now() - Duration::minutes(90),
        )
        .await
        .unwrap();
        // Importers insert without an `add` row.
        insert(
            &mut tx,
            CHAT,
            &with_source(input("C", 1, 1), BirthdaySource::File),
            now(),
        )
        .await
        .unwrap();
        create(&mut tx, OTHER, ACTOR, &input("D", 1, 1), &limits, now())
            .await
            .unwrap();
        // Edits are not additions.
        update(&mut tx, CHAT, a, &BirthdayEdit::Year(None), ACTOR, now())
            .await
            .unwrap();
        let since = now() - Duration::hours(1);
        assert_eq!(count_created_since(&mut tx, CHAT, since).await.unwrap(), 1);
        assert_eq!(count_by_chat(&mut tx, CHAT).await.unwrap(), 3);
        assert_eq!(count_by_chat(&mut tx, OTHER).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn hourly_limit_not_reset_by_delete() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let limits = Limits::default();
        for i in 0..100 {
            let id = create(
                &mut tx,
                CHAT,
                ACTOR,
                &input(&format!("N{i}"), 1, 1),
                &limits,
                now(),
            )
            .await
            .unwrap();
            delete(&mut tx, CHAT, id, ACTOR, now()).await.unwrap();
        }
        assert_eq!(count_by_chat(&mut tx, CHAT).await.unwrap(), 0);
        let error = create(&mut tx, CHAT, ACTOR, &input("N100", 1, 1), &limits, now())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Quota(QuotaError::HourlyLimit { max: 100 })
        ));
    }

    #[tokio::test]
    async fn schema_check_rejects_ok_without_date() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let mut bad = needs_review("A", "date_empty");
        bad.review_reason = None;
        let error = insert(&mut tx, CHAT, &bad, now()).await.unwrap_err();
        assert_eq!(
            crate::storage::test_util::constraint_kind(&error),
            Some(ConstraintKind::Check)
        );
    }

    #[tokio::test]
    async fn legacy_record_round_trips_with_warnings() {
        let db = db().await;
        let mut tx = chats(&db).await;
        let mut legacy = with_source(input("Long Legacy Name", 1, 1), BirthdaySource::Legacy);
        legacy.warnings = vec!["name_long", "year_future"];
        legacy.date_set_at = 0;
        let id = insert(&mut tx, CHAT, &legacy, now()).await.unwrap();
        let record = get(&mut tx, CHAT, id).await.unwrap().unwrap();
        assert_eq!(record.source, BirthdaySource::Legacy);
        assert_eq!(record.warnings, ["name_long", "year_future"]);
        assert_eq!(record.date_set_at, 0);
        assert_eq!(record.day_month(), Some(dm(1, 1)));
    }

    #[test]
    fn warnings_serialization_round_trips() {
        assert_eq!(join_warnings::<&str>(&[]), None);
        assert_eq!(join_warnings(&["a", "b"]).as_deref(), Some("a,b"));
        assert_eq!(split_warnings(Some("a,b")), ["a", "b"]);
        assert!(split_warnings(None).is_empty());
        assert!(split_warnings(Some("")).is_empty());
        for status in [BirthdayStatus::Ok, BirthdayStatus::NeedsReview] {
            assert_eq!(status.as_str().parse::<BirthdayStatus>(), Ok(status));
        }
    }
}
