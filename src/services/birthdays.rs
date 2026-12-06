//! Birthday records: add, edit, delete, list and search.
//!
//! Each mutation commits its own write transaction before returning, so the user is
//! answered only after the data is durable. Storage writes the single `change_log` row
//! and checks quotas; the service must not write a journal row itself.

use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use chrono_tz::Tz;

use crate::dialog::{self, ActiveDialog};
use crate::domain::{
    parse_add_line, parse_date, parse_year, BirthDate, BirthdaySource, DateError, DayMonth,
    InputError, Limits, Note, PersonName, Username,
};
use crate::error::{AppError, UserError};
use crate::schedule::resume_last_processed;
use crate::storage::birthdays::{Birthday, BirthdayEdit, NewBirthday};
use crate::storage::chats::{ChatDefaults, ChatKind};
use crate::storage::{BirthdayRepository, ChatRepository, Storage, StorageError, Transaction};

/// Records per page of the list, the review block and search results.
pub const PAGE_SIZE: u32 = 10;

/// Longest search query in bytes; longer ones are rejected before touching the database.
const SEARCH_QUERY_MAX_BYTES: usize = crate::domain::limits::ADD_LINE_MAX_BYTES;

/// The chat an operation is performed in, as seen in the update.
///
/// `kind` and `language_code` are used only to create a missing chat row.
#[derive(Debug, Clone, Copy)]
pub struct ChatTarget<'a> {
    /// Telegram chat id.
    pub chat_id: i64,
    /// Kind of the chat.
    pub kind: ChatKind,
    /// `language_code` of the user whose action creates the chat row.
    pub language_code: Option<&'a str>,
}

/// A validated new record; `Debug` prints no field values.
#[derive(Clone)]
pub struct NewRecord {
    /// Normalised name.
    pub name: PersonName,
    /// Day and month, optionally the year.
    pub date: BirthDate,
    /// Optional username without `@`.
    pub username: Option<Username>,
    /// Optional note.
    pub notes: Option<Note>,
}

impl NewRecord {
    /// Parses the arguments of `/add`; `current_year` is in the chat's time zone.
    pub fn parse_line(args: &str, current_year: i32) -> Result<Self, UserError> {
        let line = parse_add_line(args, current_year).map_err(UserError::InvalidInput)?;
        Ok(Self {
            name: line.name,
            date: line.date,
            username: line.username,
            notes: None,
        })
    }
}

impl fmt::Debug for NewRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NewRecord(<redacted>)")
    }
}

/// What to do when the chat already has a probable duplicate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicatePolicy {
    /// Do not save; return the duplicates so the user can confirm.
    Warn,
    /// The user pressed "Add anyway": save anyway.
    Allow,
}

/// Result of [`BirthdayService::add`].
pub enum AddOutcome {
    /// The record was saved.
    Added(Box<Added>),
    /// Nothing was saved: records with the same name key and date (by id, never empty).
    ProbableDuplicates(Vec<Birthday>),
}

impl fmt::Debug for AddOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added(added) => f.debug_tuple("Added").field(added).finish(),
            Self::ProbableDuplicates(records) => {
                write!(f, "ProbableDuplicates(len={})", records.len())
            }
        }
    }
}

/// A saved record.
#[derive(Debug, Clone)]
pub struct Added {
    /// The record as stored.
    pub record: Birthday,
    /// `Some` if this record switched reminders on.
    pub auto_enabled: Option<AutoEnabled>,
}

/// Settings shown in the "reminders are on" message after the first record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoEnabled {
    /// Time zone of the chat.
    pub timezone: Tz,
    /// Local reminder time, minutes since midnight.
    pub notify_minute: u16,
}

/// One field edit typed on the card, parsed against the stored record.
#[derive(Clone)]
pub enum EditInput<'a> {
    /// New name.
    Name(&'a str),
    /// New date; without a year the stored one is kept if still valid.
    Date(&'a str),
    /// New year or `None` to remove it; the record must have a date.
    Year(Option<&'a str>),
    /// New username (with or without `@`) or `None` to remove it.
    Username(Option<&'a str>),
}

impl fmt::Debug for EditInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let field = match self {
            Self::Name(_) => "Name",
            Self::Date(_) => "Date",
            Self::Year(_) => "Year",
            Self::Username(_) => "Username",
        };
        write!(f, "EditInput::{field}(<redacted>)")
    }
}

/// Result of [`BirthdayService::edit`].
#[derive(Debug, Clone)]
pub struct Edited {
    /// The record after the edit.
    pub record: Birthday,
    /// The stored year was dropped as invalid for the new date (29.02).
    pub year_cleared: bool,
}

/// One page of the list of `ok` records.
#[derive(Clone)]
pub struct ListPage {
    /// Records of the page, nearest birthday first.
    pub records: Vec<Birthday>,
    /// Zero-based page index actually shown (clamped to the last page).
    pub page: u32,
    /// Number of pages, at least 1.
    pub page_count: u32,
    /// Number of `ok` records in the chat.
    pub total: u64,
    /// Number of `needs_review` records (the warning block on top).
    pub needs_review: u64,
}

impl fmt::Debug for ListPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListPage")
            .field("records", &self.records.len())
            .field("page", &self.page)
            .field("page_count", &self.page_count)
            .field("total", &self.total)
            .field("needs_review", &self.needs_review)
            .finish()
    }
}

/// One page of the `needs_review` block (the "fix" button of the list).
#[derive(Clone)]
pub struct ReviewPage {
    /// Records of the page, by id.
    pub records: Vec<Birthday>,
    /// Zero-based page index actually shown (clamped to the last page).
    pub page: u32,
    /// Number of pages, at least 1.
    pub page_count: u32,
    /// Number of `needs_review` records in the chat.
    pub total: u64,
}

impl fmt::Debug for ReviewPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReviewPage")
            .field("records", &self.records.len())
            .field("page", &self.page)
            .field("page_count", &self.page_count)
            .field("total", &self.total)
            .finish()
    }
}

/// One page of search results.
#[derive(Clone)]
pub struct SearchPage {
    /// Matching records of the page, by name key and id.
    pub records: Vec<Birthday>,
    /// Zero-based page index.
    pub page: u32,
    /// Whether there is a next page.
    pub has_next: bool,
}

impl fmt::Debug for SearchPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchPage")
            .field("records", &self.records.len())
            .field("page", &self.page)
            .field("has_next", &self.has_next)
            .finish()
    }
}

/// Service of birthday records. Cheap to clone (the storage handle is shared).
#[derive(Debug, Clone)]
pub struct BirthdayService<S> {
    db: S,
    limits: Limits,
    chat_defaults: ChatDefaults,
}

impl<S: Storage> BirthdayService<S> {
    /// Creates the service; `chat_defaults` apply to lazily created chat rows.
    pub fn new(db: S, limits: Limits, chat_defaults: ChatDefaults) -> Self {
        Self {
            db,
            limits,
            chat_defaults,
        }
    }

    /// The chat's local date at `now`; its year is the `current_year` of validation.
    pub async fn local_today(
        &self,
        chat_id: i64,
        now: DateTime<Utc>,
    ) -> Result<NaiveDate, AppError> {
        let mut conn = self.db.session().await.map_err(AppError::from_storage)?;
        self.chat_today(&mut conn, chat_id, now).await
    }

    /// Adds a record by manual input in one transaction.
    ///
    /// Duplicates under [`DuplicatePolicy::Warn`] write nothing. Reminders are switched on
    /// only if never set, so a chat that turned them off stays off.
    pub async fn add(
        &self,
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        record: &NewRecord,
        duplicates: DuplicatePolicy,
        now: DateTime<Utc>,
    ) -> Result<AddOutcome, AppError> {
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        let outcome = self
            .add_in(&mut tx, target, actor_user_id, record, duplicates, now)
            .await?;
        if matches!(outcome, AddOutcome::Added(_)) {
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
        } else {
            // Nothing was added: the lazy chat row is rolled back too.
            roll_back(tx).await;
        }
        log_add_outcome(target.chat_id, &outcome);
        Ok(outcome)
    }

    /// [`Self::add`] for the wizard's confirmation: consumes the dialog in the same
    /// transaction, so a second press cannot add the record twice.
    ///
    /// If nothing is written, the dialog stays at its step. A second press gives
    /// [`UserError::DialogExpired`].
    pub async fn add_confirmed(
        &self,
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        record: &NewRecord,
        duplicates: DuplicatePolicy,
        dialog: &ActiveDialog,
        now: DateTime<Utc>,
    ) -> Result<AddOutcome, AppError> {
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, dialog, now)
            .await
            .map_err(AppError::from_dialog)?;
        let outcome = self
            .add_in(&mut tx, target, actor_user_id, record, duplicates, now)
            .await?;
        if matches!(outcome, AddOutcome::Added(_)) {
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
        } else {
            // The dialog and the lazy chat row are rolled back.
            roll_back(tx).await;
        }
        log_add_outcome(target.chat_id, &outcome);
        Ok(outcome)
    }

    /// [`Self::add`] on the caller's transaction; commit only [`AddOutcome::Added`].
    async fn add_in(
        &self,
        conn: &mut (impl BirthdayRepository + ChatRepository),
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        record: &NewRecord,
        duplicates: DuplicatePolicy,
        now: DateTime<Utc>,
    ) -> Result<AddOutcome, AppError> {
        let chat_id = target.chat_id;
        conn.ensure_chat(
            chat_id,
            target.kind,
            target.language_code,
            &self.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_storage)?;
        if duplicates == DuplicatePolicy::Warn {
            let found = conn
                .find_probable_duplicate_birthdays(chat_id, &record.name, record.date.day_month())
                .await
                .map_err(AppError::from_storage)?;
            if !found.is_empty() {
                return Ok(AddOutcome::ProbableDuplicates(found));
            }
        }
        let new = NewBirthday::from_input(
            record.name.clone(),
            record.date,
            record.username.clone(),
            record.notes.clone(),
            BirthdaySource::Input,
            actor_user_id,
            now,
        );
        let id = conn
            .create_birthday(chat_id, actor_user_id, &new, &self.limits, now)
            .await
            .map_err(AppError::from_storage)?;
        let auto_enabled = enable_if_unset(conn, chat_id, now).await?;
        let saved = conn
            .get_birthday(chat_id, id)
            .await
            .map_err(AppError::from_storage)?
            .ok_or_else(|| AppError::internal("services.birthdays.add", StorageError::NotFound))?;
        Ok(AddOutcome::Added(Box::new(Added {
            record: saved,
            auto_enabled,
        })))
    }

    /// Probable duplicates of a record about to be added (read-only).
    pub async fn find_duplicates(
        &self,
        chat_id: i64,
        name: &PersonName,
        day_month: DayMonth,
    ) -> Result<Vec<Birthday>, AppError> {
        let mut conn = self.db.session().await.map_err(AppError::from_storage)?;
        conn.find_probable_duplicate_birthdays(chat_id, name, day_month)
            .await
            .map_err(AppError::from_storage)
    }

    /// Edits one field of a record by id within the chat.
    ///
    /// Invalid input is [`UserError::InvalidInput`]; a record of another chat is
    /// [`UserError::NotFound`].
    pub async fn edit(
        &self,
        chat_id: i64,
        id: i64,
        input: &EditInput<'_>,
        actor_user_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<Edited, AppError> {
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        let current = tx
            .get_birthday(chat_id, id)
            .await
            .map_err(AppError::from_storage)?
            .ok_or(AppError::User(UserError::NotFound))?;
        let current_year = self.chat_today(&mut tx, chat_id, now).await?.year();
        let (edit, year_cleared) = parse_edit(&current, input, current_year)?;
        let record = tx
            .update_birthday(chat_id, id, &edit, actor_user_id, now)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        tracing::info!(
            event = "birthday_edited",
            chat_id,
            birthday_id = id,
            field = field_name(input),
            "birthday edited"
        );
        Ok(Edited {
            record,
            year_cleared,
        })
    }

    /// One page of the chat's `ok` records, nearest birthday first.
    ///
    /// `page` is zero-based and clamped to the last page.
    pub async fn list_page(
        &self,
        chat_id: i64,
        page: u32,
        now: DateTime<Utc>,
    ) -> Result<ListPage, AppError> {
        // A deferred read transaction: one WAL snapshot for every read.
        let mut tx = self.db.begin_read().await.map_err(AppError::from_storage)?;
        let today = self.chat_today(&mut tx, chat_id, now).await?;
        let total = tx
            .count_ok_birthdays(chat_id)
            .await
            .map_err(AppError::from_storage)?;
        let needs_review = tx
            .count_needs_review_birthdays(chat_id)
            .await
            .map_err(AppError::from_storage)?;
        let page_count = count_pages(total);
        let page = page.min(page_count.saturating_sub(1));
        let records = tx
            .list_birthdays_page(chat_id, today, page.saturating_mul(PAGE_SIZE), PAGE_SIZE)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        Ok(ListPage {
            records,
            page,
            page_count,
            total,
            needs_review,
        })
    }

    /// One page of the chat's `needs_review` records; `page` is clamped to the last page.
    pub async fn list_needs_review(&self, chat_id: i64, page: u32) -> Result<ReviewPage, AppError> {
        // A deferred read transaction: one WAL snapshot for every read.
        let mut tx = self.db.begin_read().await.map_err(AppError::from_storage)?;
        let total = tx
            .count_needs_review_birthdays(chat_id)
            .await
            .map_err(AppError::from_storage)?;
        let page_count = count_pages(total);
        let page = page.min(page_count.saturating_sub(1));
        let records = tx
            .list_needs_review_birthdays(chat_id, page.saturating_mul(PAGE_SIZE), PAGE_SIZE)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        Ok(ReviewPage {
            records,
            page,
            page_count,
            total,
        })
    }

    /// Case-insensitive substring search by name or username (`%` and `_` are literal).
    ///
    /// A blank query finds nothing; an over-long one is [`InputError::TooLong`].
    pub async fn search(
        &self,
        chat_id: i64,
        query: &str,
        page: u32,
    ) -> Result<SearchPage, AppError> {
        if query.len() > SEARCH_QUERY_MAX_BYTES {
            return Err(AppError::User(UserError::InvalidInput(InputError::TooLong)));
        }
        let mut conn = self.db.session().await.map_err(AppError::from_storage)?;
        // One extra row tells whether there is a next page without a COUNT.
        let mut records = conn
            .search_birthdays(
                chat_id,
                query,
                PAGE_SIZE + 1,
                page.saturating_mul(PAGE_SIZE),
            )
            .await
            .map_err(AppError::from_storage)?;
        let has_next = records.len() > PAGE_SIZE as usize;
        records.truncate(PAGE_SIZE as usize);
        Ok(SearchPage {
            records,
            page,
            has_next,
        })
    }

    async fn chat_today(
        &self,
        conn: &mut impl ChatRepository,
        chat_id: i64,
        now: DateTime<Utc>,
    ) -> Result<NaiveDate, AppError> {
        let timezone = conn
            .get_chat(chat_id)
            .await
            .map_err(AppError::from_storage)?
            .map_or(self.chat_defaults.timezone, |chat| chat.timezone);
        Ok(now.with_timezone(&timezone).date_naive())
    }
}

/// Switches reminders on if never set; `None` if the flag was already set.
async fn enable_if_unset(
    conn: &mut impl ChatRepository,
    chat_id: i64,
    now: DateTime<Utc>,
) -> Result<Option<AutoEnabled>, AppError> {
    let chat = conn
        .get_chat(chat_id)
        .await
        .map_err(AppError::from_storage)?
        .ok_or_else(|| AppError::internal("services.birthdays.chat_row", StorageError::NotFound))?;
    if chat.notifications_enabled.is_some() {
        return Ok(None);
    }
    let resume_date = resume_last_processed(now, chat.timezone, chat.notify_minute);
    let switched = conn
        .enable_chat_notifications_if_unset(chat_id, resume_date, now)
        .await
        .map_err(AppError::from_storage)?;
    Ok(switched.then_some(AutoEnabled {
        timezone: chat.timezone,
        notify_minute: chat.notify_minute,
    }))
}

/// Parses an [`EditInput`]; also returns whether the stored year is dropped.
fn parse_edit(
    current: &Birthday,
    input: &EditInput<'_>,
    current_year: i32,
) -> Result<(BirthdayEdit, bool), AppError> {
    let invalid = |error: InputError| AppError::User(UserError::InvalidInput(error));
    let edit = match input {
        EditInput::Name(text) => {
            let name = PersonName::parse(text).map_err(|e| invalid(InputError::Name(e)))?;
            BirthdayEdit::Name(name)
        }
        EditInput::Date(text) => {
            let date = parse_date(text, current_year).map_err(|e| invalid(InputError::Date(e)))?;
            return Ok(keep_year(date, current.year, current_year));
        }
        EditInput::Year(None) => BirthdayEdit::Year(None),
        EditInput::Year(Some(text)) => {
            let day_month = current
                .day_month()
                .ok_or_else(|| invalid(InputError::Date(DateError::Empty)))?;
            let year = parse_year(text, day_month, current_year)
                .map_err(|e| invalid(InputError::Date(e)))?;
            BirthdayEdit::Year(Some(year))
        }
        EditInput::Username(None) => BirthdayEdit::Username(None),
        EditInput::Username(Some(text)) => {
            let username = Username::parse(text).map_err(|e| invalid(InputError::Username(e)))?;
            BirthdayEdit::Username(Some(username))
        }
    };
    Ok((edit, false))
}

/// A date without a year keeps the stored year if still valid, else clears it.
fn keep_year(date: BirthDate, stored_year: Option<u16>, current_year: i32) -> (BirthdayEdit, bool) {
    let Some(year) = stored_year.filter(|_| date.year().is_none()) else {
        return (BirthdayEdit::Date(date), false);
    };
    match BirthDate::new(date.day_month(), Some(u32::from(year)), current_year) {
        Ok(with_year) => (BirthdayEdit::Date(with_year), false),
        Err(_) => (BirthdayEdit::Date(date), true),
    }
}

/// Name of the edited field for the log.
fn field_name(input: &EditInput<'_>) -> &'static str {
    match input {
        EditInput::Name(_) => "name",
        EditInput::Date(_) => "date",
        EditInput::Year(_) => "year",
        EditInput::Username(_) => "username",
    }
}

/// Number of pages of [`PAGE_SIZE`] records for `total` records, at least 1.
fn count_pages(total: u64) -> u32 {
    let pages = total.div_ceil(u64::from(PAGE_SIZE)).max(1);
    u32::try_from(pages).unwrap_or(u32::MAX)
}

/// Rolls `tx` back; a failure is only logged, since the transaction is discarded anyway.
async fn roll_back(tx: impl Transaction) {
    if let Err(error) = tx.rollback().await {
        tracing::warn!(
            event = "rollback_failed",
            error_code = error.context(),
            "transaction rollback failed: {error}"
        );
    }
}

/// Logs the result of an add (no personal data).
fn log_add_outcome(chat_id: i64, outcome: &AddOutcome) {
    match outcome {
        AddOutcome::Added(added) => tracing::info!(
            event = "birthday_added",
            chat_id,
            birthday_id = added.record.id,
            auto_enabled = added.auto_enabled.is_some(),
            "birthday added"
        ),
        AddOutcome::ProbableDuplicates(found) => tracing::debug!(
            event = "birthday_duplicate_warning",
            chat_id,
            count = found.len(),
            "probable duplicate found"
        ),
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::storage::birthdays as store;
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::test_util::{db, now};

    const CHAT: i64 = -1001;
    const OTHER: i64 = -1002;
    const ACTOR: Option<i64> = Some(111);
    const TARGET: ChatTarget<'static> = ChatTarget {
        chat_id: CHAT,
        kind: ChatKind::Supergroup,
        language_code: None,
    };

    fn service(db: &SqliteStorage) -> BirthdayService<SqliteStorage> {
        BirthdayService::new(db.clone(), Limits::default(), ChatDefaults::default())
    }

    /// Reads one record of the chat.
    async fn get_record(db: &SqliteStorage, chat_id: i64, id: i64) -> Result<Birthday, AppError> {
        let mut conn = db.session().await.map_err(AppError::from_storage)?;
        conn.get_birthday(chat_id, id)
            .await
            .map_err(AppError::from_storage)?
            .ok_or(AppError::User(UserError::NotFound))
    }

    /// Deletes a record the way the card does.
    async fn delete_record(
        db: &SqliteStorage,
        chat_id: i64,
        id: i64,
        actor_user_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<(), AppError> {
        let mut tx = db.begin().await.map_err(AppError::from_storage)?;
        tx.delete_birthday(chat_id, id, actor_user_id, now)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)
    }

    fn service_with(db: &SqliteStorage, limits: Limits) -> BirthdayService<SqliteStorage> {
        BirthdayService::new(db.clone(), limits, ChatDefaults::default())
    }

    fn record(line: &str) -> NewRecord {
        NewRecord::parse_line(line, 2026).unwrap()
    }

    async fn add_ok(service: &BirthdayService<SqliteStorage>, line: &str) -> Birthday {
        match service
            .add(&TARGET, ACTOR, &record(line), DuplicatePolicy::Allow, now())
            .await
            .unwrap()
        {
            AddOutcome::Added(added) => added.record,
            AddOutcome::ProbableDuplicates(_) => panic!("unexpected duplicate"),
        }
    }

    async fn journal(db: &SqliteStorage) -> Vec<(String, Option<i64>)> {
        sqlx::query_as("SELECT action, entity_id FROM change_log ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap()
    }

    async fn count(db: &SqliteStorage, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
    }

    async fn notifications(db: &SqliteStorage, chat_id: i64) -> (Option<bool>, Option<NaiveDate>) {
        let mut conn = db.session().await.unwrap();
        let chat = conn.get_chat(chat_id).await.unwrap().unwrap();
        (chat.notifications_enabled, chat.last_processed_date)
    }

    async fn set_enabled(db: &SqliteStorage, chat_id: i64, enabled: bool) {
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            chat_id,
            ChatKind::Group,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        tx.set_chat_notifications_enabled(chat_id, enabled, now())
            .await
            .unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    fn user_error(error: AppError) -> UserError {
        match error {
            AppError::User(user) => user,
            other => panic!("expected a user error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn duplicate_without_confirmation_creates_nothing() {
        let db = db().await;
        let service = service(&db);
        let first = add_ok(&service, "Иван Иванов, 15.03").await;
        // Same name key (case and spaces differ), same day and month.
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("иван   ИВАНОВ, 15.03.1990"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        let AddOutcome::ProbableDuplicates(found) = outcome else {
            panic!("expected a duplicate warning");
        };
        assert_eq!(found.iter().map(|b| b.id).collect::<Vec<_>>(), [first.id]);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 1);
        assert_eq!(journal(&db).await.len(), 1, "warning writes no journal row");
    }

    #[tokio::test]
    async fn duplicate_with_confirmation_creates_second_record() {
        let db = db().await;
        let service = service(&db);
        add_ok(&service, "Иван Иванов, 15.03").await;
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("Иван Иванов, 15.03"),
                DuplicatePolicy::Allow,
                now(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, AddOutcome::Added(_)));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 2);
        let found = service
            .find_duplicates(
                CHAT,
                &PersonName::parse("ИВАН иванов").unwrap(),
                DayMonth::new(15, 3).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 2);
    }

    #[tokio::test]
    async fn other_day_or_other_chat_is_not_a_duplicate() {
        let db = db().await;
        let service = service(&db);
        add_ok(&service, "Иван, 15.03").await;
        let other_day = service
            .add(
                &TARGET,
                ACTOR,
                &record("Иван, 16.03"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        assert!(matches!(other_day, AddOutcome::Added(_)));
        let other_chat = ChatTarget {
            chat_id: OTHER,
            ..TARGET
        };
        let outcome = service
            .add(
                &other_chat,
                ACTOR,
                &record("Иван, 15.03"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, AddOutcome::Added(_)));
    }

    #[tokio::test]
    async fn duplicate_warning_rolls_back_the_transaction() {
        let db = db().await;
        let service = service(&db);
        // The warning path must roll back even a lazily created chat row.
        add_ok(&service, "Anna, 01.02").await;
        let rows_before = count(&db, "SELECT COUNT(*) FROM chats").await;
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("Anna, 01.02"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        assert!(matches!(outcome, AddOutcome::ProbableDuplicates(_)));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM chats").await, rows_before);
    }

    #[tokio::test]
    async fn first_add_enables_with_one_add_row() {
        let db = db().await;
        let service = service(&db);
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("Anna, 01.02"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        let AddOutcome::Added(added) = outcome else {
            panic!("expected a saved record");
        };
        let defaults = ChatDefaults::default();
        assert_eq!(
            added.auto_enabled,
            Some(AutoEnabled {
                timezone: defaults.timezone,
                notify_minute: defaults.notify_minute,
            })
        );
        let expected_resume =
            resume_last_processed(now(), defaults.timezone, defaults.notify_minute);
        assert_eq!(
            notifications(&db, CHAT).await,
            (Some(true), Some(expected_resume))
        );
        assert_eq!(
            journal(&db).await,
            [("add".to_owned(), Some(added.record.id))]
        );
    }

    #[tokio::test]
    async fn disabled_chat_is_not_enabled_by_add() {
        let db = db().await;
        set_enabled(&db, CHAT, false).await;
        let before = notifications(&db, CHAT).await;
        let service = service(&db);
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("Anna, 01.02"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        let AddOutcome::Added(added) = outcome else {
            panic!("expected a saved record");
        };
        assert_eq!(added.auto_enabled, None);
        assert_eq!(notifications(&db, CHAT).await, before);
        assert_eq!(before.0, Some(false));
    }

    #[tokio::test]
    async fn enabled_chat_is_unchanged_and_second_add_reports_nothing() {
        let db = db().await;
        let service = service(&db);
        add_ok(&service, "Anna, 01.02").await;
        let before = notifications(&db, CHAT).await;
        let later = now() + Duration::days(3);
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("Boris, 03.04"),
                DuplicatePolicy::Warn,
                later,
            )
            .await
            .unwrap();
        let AddOutcome::Added(added) = outcome else {
            panic!("expected a saved record");
        };
        assert_eq!(added.auto_enabled, None);
        assert_eq!(
            notifications(&db, CHAT).await,
            before,
            "resume date is not moved"
        );
    }

    #[tokio::test]
    async fn add_without_start_creates_chat_row_with_language() {
        let db = db().await;
        let service = service(&db);
        let target = ChatTarget {
            chat_id: 77,
            kind: ChatKind::Private,
            language_code: Some("en-US"),
        };
        service
            .add(
                &target,
                ACTOR,
                &record("Anna, 01.02"),
                DuplicatePolicy::Warn,
                now(),
            )
            .await
            .unwrap();
        let mut conn = db.session().await.unwrap();
        let chat = conn.get_chat(77).await.unwrap().unwrap();
        assert_eq!(chat.kind, ChatKind::Private);
        assert_eq!(chat.language, crate::i18n::Lang::En);
    }

    #[tokio::test]
    async fn chat_quota_maps_to_limit_reached_and_rolls_back() {
        let db = db().await;
        let limits = Limits {
            max_birthdays_per_chat: 3,
            ..Limits::default()
        };
        let service = service_with(&db, limits);
        for line in ["A a, 01.01", "B b, 02.01", "C c, 03.01"] {
            add_ok(&service, line).await;
        }
        let error = service
            .add(
                &TARGET,
                ACTOR,
                &record("D d, 04.01"),
                DuplicatePolicy::Allow,
                now(),
            )
            .await
            .unwrap_err();
        assert_eq!(user_error(error), UserError::LimitReached { limit: 3 });
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 3);
        assert_eq!(
            journal(&db).await.len(),
            3,
            "rejected add leaves no journal row"
        );
    }

    #[tokio::test]
    async fn hourly_limit_after_deletes_maps_to_limit_reached() {
        let db = db().await;
        let limits = Limits {
            max_new_per_hour: 2,
            ..Limits::default()
        };
        let service = service_with(&db, limits);
        let a = add_ok(&service, "A a, 01.01").await;
        let b = add_ok(&service, "B b, 02.01").await;
        delete_record(&db, CHAT, a.id, ACTOR, now()).await.unwrap();
        delete_record(&db, CHAT, b.id, ACTOR, now()).await.unwrap();
        let error = service
            .add(
                &TARGET,
                ACTOR,
                &record("C c, 03.01"),
                DuplicatePolicy::Allow,
                now(),
            )
            .await
            .unwrap_err();
        assert_eq!(user_error(error), UserError::LimitReached { limit: 2 });
        // An hour later the slots are free again.
        let later = now() + Duration::hours(1) + Duration::seconds(1);
        let outcome = service
            .add(
                &TARGET,
                ACTOR,
                &record("C c, 03.01"),
                DuplicatePolicy::Allow,
                later,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, AddOutcome::Added(_)));
    }

    #[tokio::test]
    async fn parse_line_rejects_with_specific_reason() {
        let error = NewRecord::parse_line("Иван, 31.02", 2026).unwrap_err();
        assert_eq!(
            error,
            UserError::InvalidInput(InputError::Date(DateError::DayOutOfRange {
                day: 31,
                month: 2
            }))
        );
        assert!(NewRecord::parse_line("O'Brien;01-01", 2026).is_ok());
    }

    #[tokio::test]
    async fn edit_writes_one_edit_row() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02").await;
        let edited = service
            .edit(
                CHAT,
                saved.id,
                &EditInput::Name("Анна Петровна"),
                ACTOR,
                now(),
            )
            .await
            .unwrap();
        assert_eq!(edited.record.name.as_str(), "Анна Петровна");
        assert!(!edited.year_cleared);
        assert_eq!(
            journal(&db).await,
            [
                ("add".to_owned(), Some(saved.id)),
                ("edit".to_owned(), Some(saved.id))
            ]
        );
    }

    #[tokio::test]
    async fn invalid_date_is_rejected_and_old_value_kept() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02.1990").await;
        let error = service
            .edit(CHAT, saved.id, &EditInput::Date("31.04"), ACTOR, now())
            .await
            .unwrap_err();
        assert_eq!(
            user_error(error),
            UserError::InvalidInput(InputError::Date(DateError::DayOutOfRange {
                day: 31,
                month: 4
            }))
        );
        let stored = get_record(&db, CHAT, saved.id).await.unwrap();
        assert_eq!(stored, saved);
        assert_eq!(journal(&db).await.len(), 1, "rejected edit writes no row");
    }

    #[tokio::test]
    async fn invalid_name_and_username_are_rejected() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02").await;
        let error = service
            .edit(CHAT, saved.id, &EditInput::Name("http://x.y"), ACTOR, now())
            .await
            .unwrap_err();
        assert!(matches!(
            user_error(error),
            UserError::InvalidInput(InputError::Name(_))
        ));
        let error = service
            .edit(
                CHAT,
                saved.id,
                &EditInput::Username(Some("abc")),
                ACTOR,
                now(),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            user_error(error),
            UserError::InvalidInput(InputError::Username(_))
        ));
        assert_eq!(get_record(&db, CHAT, saved.id).await.unwrap(), saved);
    }

    #[tokio::test]
    async fn date_without_year_keeps_valid_stored_year() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02.1990").await;
        let edited = service
            .edit(CHAT, saved.id, &EditInput::Date("05.06"), ACTOR, now())
            .await
            .unwrap();
        assert_eq!((edited.record.day, edited.record.month), (Some(5), Some(6)));
        assert_eq!(edited.record.year, Some(1990));
        assert!(!edited.year_cleared);
    }

    #[tokio::test]
    async fn feb29_without_year_clears_non_leap_stored_year() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02.2001").await;
        let edited = service
            .edit(CHAT, saved.id, &EditInput::Date("29.02"), ACTOR, now())
            .await
            .unwrap();
        assert_eq!(
            (edited.record.day, edited.record.month),
            (Some(29), Some(2))
        );
        assert_eq!(edited.record.year, None);
        assert!(edited.year_cleared);
    }

    #[tokio::test]
    async fn year_edit_is_validated_against_stored_date() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 29.02").await;
        let error = service
            .edit(CHAT, saved.id, &EditInput::Year(Some("2001")), ACTOR, now())
            .await
            .unwrap_err();
        assert_eq!(
            user_error(error),
            UserError::InvalidInput(InputError::Date(DateError::NotLeapYear { year: 2001 }))
        );
        let edited = service
            .edit(CHAT, saved.id, &EditInput::Year(Some("2000")), ACTOR, now())
            .await
            .unwrap();
        assert_eq!(edited.record.year, Some(2000));
        let error = service
            .edit(CHAT, saved.id, &EditInput::Year(Some("2027")), ACTOR, now())
            .await
            .unwrap_err();
        assert!(matches!(
            user_error(error),
            UserError::InvalidInput(InputError::Date(DateError::YearInFuture { .. }))
        ));
        let cleared = service
            .edit(CHAT, saved.id, &EditInput::Year(None), ACTOR, now())
            .await
            .unwrap();
        assert_eq!(cleared.record.year, None);
    }

    #[tokio::test]
    async fn username_set_and_clear() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02").await;
        let edited = service
            .edit(
                CHAT,
                saved.id,
                &EditInput::Username(Some("@anna_k")),
                ACTOR,
                now(),
            )
            .await
            .unwrap();
        assert_eq!(
            edited.record.username.as_ref().map(Username::as_str),
            Some("anna_k")
        );
        let edited = service
            .edit(CHAT, saved.id, &EditInput::Username(None), ACTOR, now())
            .await
            .unwrap();
        assert_eq!(edited.record.username, None);
    }

    #[tokio::test]
    async fn edit_and_delete_of_foreign_or_missing_record_is_not_found() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02").await;
        for error in [
            service
                .edit(OTHER, saved.id, &EditInput::Name("Boris"), ACTOR, now())
                .await
                .unwrap_err(),
            delete_record(&db, OTHER, saved.id, ACTOR, now())
                .await
                .unwrap_err(),
            get_record(&db, OTHER, saved.id).await.unwrap_err(),
            delete_record(&db, CHAT, saved.id + 100, ACTOR, now())
                .await
                .unwrap_err(),
        ] {
            assert_eq!(user_error(error), UserError::NotFound);
        }
        assert_eq!(get_record(&db, CHAT, saved.id).await.unwrap(), saved);
        assert_eq!(journal(&db).await.len(), 1);
    }

    #[tokio::test]
    async fn second_delete_is_not_found_and_writes_nothing() {
        let db = db().await;
        let service = service(&db);
        let saved = add_ok(&service, "Anna, 01.02").await;
        delete_record(&db, CHAT, saved.id, ACTOR, now())
            .await
            .unwrap();
        let error = delete_record(&db, CHAT, saved.id, ACTOR, now())
            .await
            .unwrap_err();
        assert_eq!(user_error(error), UserError::NotFound);
        let error = service
            .edit(CHAT, saved.id, &EditInput::Name("Boris"), ACTOR, now())
            .await
            .unwrap_err();
        assert_eq!(user_error(error), UserError::NotFound);
        assert_eq!(
            journal(&db).await,
            [
                ("add".to_owned(), Some(saved.id)),
                ("delete".to_owned(), Some(saved.id))
            ]
        );
    }

    #[tokio::test]
    async fn delete_by_id_removes_exactly_the_chosen_record() {
        let db = db().await;
        let service = service(&db);
        let a = add_ok(&service, "Anna, 01.02").await;
        let b = add_ok(&service, "Boris, 03.04").await;
        let c = add_ok(&service, "Clara, 05.06").await;
        delete_record(&db, CHAT, b.id, ACTOR, now()).await.unwrap();
        delete_record(&db, CHAT, a.id, Some(222), now())
            .await
            .unwrap();
        let page = service.list_page(CHAT, 0, now()).await.unwrap();
        assert_eq!(
            page.records.iter().map(|r| r.id).collect::<Vec<_>>(),
            [c.id]
        );
    }

    #[tokio::test]
    async fn five_hundred_records_page_through_completely() {
        let db = db().await;
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        for i in 0..500u32 {
            let new = NewBirthday::from_input(
                PersonName::parse(&format!("Person {i}")).unwrap(),
                BirthDate::new(DayMonth::new(i % 28 + 1, i % 12 + 1).unwrap(), None, 2026).unwrap(),
                None,
                None,
                BirthdaySource::File,
                None,
                now(),
            );
            tx.insert_birthday(CHAT, &new, now()).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();
        let service = service(&db);
        let first = service.list_page(CHAT, 0, now()).await.unwrap();
        assert_eq!(
            (first.page_count, first.total, first.needs_review),
            (50, 500, 0)
        );
        let mut seen = Vec::new();
        for page in 0..first.page_count {
            let shown = service.list_page(CHAT, page, now()).await.unwrap();
            assert_eq!(shown.page, page);
            assert_eq!(shown.records.len(), PAGE_SIZE as usize);
            seen.extend(shown.records.iter().map(|r| r.id));
        }
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), 500);
        // The order is stable between calls.
        let again = service.list_page(CHAT, 7, now()).await.unwrap();
        assert_eq!(
            again.records.iter().map(|r| r.id).collect::<Vec<_>>(),
            seen[70..80].to_vec()
        );
    }

    #[tokio::test]
    async fn page_past_end_is_clamped_and_empty_chat_has_one_page() {
        let db = db().await;
        let service = service(&db);
        let empty = service.list_page(CHAT, 3, now()).await.unwrap();
        assert_eq!((empty.page, empty.page_count, empty.total), (0, 1, 0));
        assert!(empty.records.is_empty());
        for i in 0..11 {
            add_ok(&service, &format!("Name {i}, {:02}.01", i + 1)).await;
        }
        let last = service.list_page(CHAT, 9, now()).await.unwrap();
        assert_eq!((last.page, last.page_count, last.records.len()), (1, 2, 1));
    }

    #[tokio::test]
    async fn list_starts_from_chat_local_today() {
        let db = db().await;
        let service = service(&db);
        // now() is 14.03 in Moscow: 14.03 comes first, 13.03 last.
        add_ok(&service, "Past, 13.03").await;
        add_ok(&service, "Today, 14.03").await;
        add_ok(&service, "Next, 15.03").await;
        let page = service.list_page(CHAT, 0, now()).await.unwrap();
        let names: Vec<&str> = page.records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Today", "Next", "Past"]);
        assert_eq!(
            service.local_today(CHAT, now()).await.unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 14).unwrap()
        );
    }

    #[tokio::test]
    async fn needs_review_block_counts_and_pages() {
        let db = db().await;
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        for i in 0..12 {
            let new = NewBirthday {
                name: PersonName::from_stored(format!("Legacy {i}")),
                day_month: None,
                year: None,
                username: None,
                notes: None,
                source: BirthdaySource::Legacy,
                review_reason: Some(store::REVIEW_DATE_EMPTY),
                warnings: Vec::new(),
                date_set_at: 0,
                created_by: None,
            };
            tx.insert_birthday(CHAT, &new, now()).await.unwrap();
        }
        Transaction::commit(tx).await.unwrap();
        let service = service(&db);
        let list = service.list_page(CHAT, 0, now()).await.unwrap();
        assert_eq!((list.total, list.needs_review), (0, 12));
        let review = service.list_needs_review(CHAT, 5).await.unwrap();
        assert_eq!((review.page, review.page_count, review.total), (1, 2, 12));
        assert_eq!(review.records.len(), 2);
        // Year edit on a record without a date is rejected with a reason.
        let id = review.records[0].id;
        let error = service
            .edit(CHAT, id, &EditInput::Year(Some("1990")), ACTOR, now())
            .await
            .unwrap_err();
        assert_eq!(
            user_error(error),
            UserError::InvalidInput(InputError::Date(DateError::Empty))
        );
        // Fixing the date makes the record ok.
        let fixed = service
            .edit(CHAT, id, &EditInput::Date("01.01"), ACTOR, now())
            .await
            .unwrap();
        assert_eq!(fixed.record.status, store::BirthdayStatus::Ok);
    }

    #[tokio::test]
    async fn search_pages_and_matches_wildcards_literally() {
        let db = db().await;
        let service = service(&db);
        for i in 0..12 {
            add_ok(&service, &format!("Анна {i}, {:02}.02", i + 1)).await;
        }
        add_ok(&service, "Борис, 01.03, @boris_100").await;
        let first = service.search(CHAT, "АННА", 0).await.unwrap();
        assert_eq!(first.records.len(), PAGE_SIZE as usize);
        assert!(first.has_next);
        let second = service.search(CHAT, "анна", 1).await.unwrap();
        assert_eq!(second.records.len(), 2);
        assert!(!second.has_next);
        let by_username = service.search(CHAT, "@BORIS", 0).await.unwrap();
        assert_eq!(by_username.records.len(), 1);
        assert!(service
            .search(CHAT, "%", 0)
            .await
            .unwrap()
            .records
            .is_empty());
        assert!(service
            .search(CHAT, "   ", 0)
            .await
            .unwrap()
            .records
            .is_empty());
        assert!(service
            .search(OTHER, "анна", 0)
            .await
            .unwrap()
            .records
            .is_empty());
    }

    #[tokio::test]
    async fn search_rejects_huge_query_without_db() {
        let db = db().await;
        let service = service(&db);
        let query = "a".repeat(SEARCH_QUERY_MAX_BYTES + 1);
        let error = service.search(CHAT, &query, 0).await.unwrap_err();
        assert_eq!(
            user_error(error),
            UserError::InvalidInput(InputError::TooLong)
        );
    }

    #[test]
    fn debug_of_inputs_and_outcomes_has_no_personal_data() {
        let new = record("Секретов Иван, 15.03.1990, @secret_user");
        let rendered = format!(
            "{new:?} {:?} {:?}",
            EditInput::Name("Секретов"),
            AddOutcome::ProbableDuplicates(Vec::new())
        );
        for leak in ["Секретов", "15", "1990", "secret_user"] {
            assert!(!rendered.contains(leak), "{leak} leaked: {rendered}");
        }
    }

    #[test]
    fn count_pages_bounds() {
        assert_eq!(count_pages(0), 1);
        assert_eq!(count_pages(10), 1);
        assert_eq!(count_pages(11), 2);
        assert_eq!(count_pages(500), 50);
    }
}
