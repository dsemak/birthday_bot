//! `healthcheck` verdict and the maintainer's `/status` and `/backup`
//! reports.
//!
//! A timestamp in the future beyond a threshold counts as stale, so a wrong
//! value never makes a dead bot look healthy. Reports hold only numbers,
//! timestamps and codes: no ids, names or texts.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, TimeDelta, Utc};

use crate::ops::backup::{BackupError, Snapshot};
use crate::storage::meta::MetaKey;
use crate::storage::{MetaRepository, StatsRepository, Storage, StorageError};

/// Maximum age of the last scheduler tick for a healthy bot.
const MAX_TICK_AGE: TimeDelta = TimeDelta::minutes(3);

/// Maximum age of the last successful backup: one day plus a 2 h margin.
pub const MAX_BACKUP_AGE: TimeDelta = TimeDelta::hours(26);

/// Delivery lag SLO: 99 % of deliveries leave at most this long after
/// their slot.
pub const DELIVERY_LAG_SLO: TimeDelta = TimeDelta::seconds(120);

/// Window of the delivery counters of `/status`.
const STATUS_WINDOW: TimeDelta = TimeDelta::hours(24);

/// Version of the running binary.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum length of the backup error code in the report.
const MAX_ERROR_CODE_LEN: usize = 64;

/// Format of timestamps in maintainer texts.
const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S UTC";

/// Why the bot is unhealthy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum HealthProblem {
    /// The scheduler never ticked.
    TickMissing,
    /// Last tick older than [`MAX_TICK_AGE`] or in the future.
    TickStale {
        /// `now − last_tick_at`, seconds.
        age_secs: i64,
    },
    /// No snapshot succeeded yet.
    BackupMissing,
    /// Last backup older than [`MAX_BACKUP_AGE`] or in the future.
    BackupStale {
        /// `now − last_backup_at`, seconds.
        age_secs: i64,
    },
}

impl fmt::Display for HealthProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TickMissing => f.write_str("tick: never"),
            Self::TickStale { age_secs } => write!(
                f,
                "tick: stale, {age_secs}s ago (limit {}s)",
                MAX_TICK_AGE.num_seconds()
            ),
            Self::BackupMissing => f.write_str("backup: never"),
            Self::BackupStale { age_secs } => write!(
                f,
                "backup: stale, {age_secs}s ago (limit {}s)",
                MAX_BACKUP_AGE.num_seconds()
            ),
        }
    }
}

/// Result of a health check.
#[derive(Clone, PartialEq, Eq)]
pub struct HealthReport {
    /// Time of the check.
    pub checked_at: DateTime<Utc>,
    /// `meta.last_tick_at`.
    pub last_tick_at: Option<DateTime<Utc>>,
    /// `meta.last_backup_at`.
    pub last_backup_at: Option<DateTime<Utc>>,
    /// `meta.last_backup_error`, sanitized; informational only.
    pub last_backup_error: Option<String>,
    /// Problems found; empty means healthy.
    pub problems: Vec<HealthProblem>,
}

impl HealthReport {
    /// Builds a report from the raw values.
    pub fn new(
        checked_at: DateTime<Utc>,
        last_tick_at: Option<DateTime<Utc>>,
        last_backup_at: Option<DateTime<Utc>>,
        last_backup_error: Option<String>,
    ) -> Self {
        Self {
            checked_at,
            last_tick_at,
            last_backup_at,
            last_backup_error: last_backup_error.map(|code| sanitize_code(&code)),
            problems: evaluate(checked_at, last_tick_at, last_backup_at),
        }
    }

    /// No problem found (exit code 0).
    pub fn is_healthy(&self) -> bool {
        self.problems.is_empty()
    }
}

impl fmt::Debug for HealthReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HealthReport")
            .field("checked_at", &self.checked_at)
            .field("last_tick_at", &self.last_tick_at)
            .field("last_backup_at", &self.last_backup_at)
            .field("last_backup_error", &self.last_backup_error)
            .field("problems", &self.problems.len())
            .finish()
    }
}

impl fmt::Display for HealthReport {
    /// One line without personal data, e.g. `ok; tick 12s ago; backup 3600s ago`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_healthy() {
            f.write_str("ok")?;
            if let Some(tick) = self.last_tick_at {
                write!(f, "; tick {}s ago", age(self.checked_at, tick))?;
            }
            if let Some(backup) = self.last_backup_at {
                write!(f, "; backup {}s ago", age(self.checked_at, backup))?;
            }
        } else {
            f.write_str("unhealthy")?;
            for problem in &self.problems {
                write!(f, "; {problem}")?;
            }
        }
        if let Some(code) = &self.last_backup_error {
            write!(f, "; last backup error: {code}")?;
        }
        Ok(())
    }
}

fn age(now: DateTime<Utc>, then: DateTime<Utc>) -> i64 {
    now.signed_duration_since(then).num_seconds()
}

/// Keeps only `[A-Za-z0-9._-]`, length-capped, so a tampered `meta` value
/// cannot inject text into the output.
fn sanitize_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(MAX_ERROR_CODE_LEN)
        .collect()
}

fn is_fresh(now: DateTime<Utc>, then: DateTime<Utc>, max_age: TimeDelta) -> bool {
    let age = now.signed_duration_since(then);
    age <= max_age && age >= -max_age
}

/// Pure health verdict; both age bounds are inclusive.
fn evaluate(
    now: DateTime<Utc>,
    last_tick_at: Option<DateTime<Utc>>,
    last_backup_at: Option<DateTime<Utc>>,
) -> Vec<HealthProblem> {
    let mut problems = Vec::new();
    match last_tick_at {
        None => problems.push(HealthProblem::TickMissing),
        Some(tick) if !is_fresh(now, tick, MAX_TICK_AGE) => {
            problems.push(HealthProblem::TickStale {
                age_secs: age(now, tick),
            });
        }
        Some(_) => {}
    }
    match last_backup_at {
        None => problems.push(HealthProblem::BackupMissing),
        Some(backup) if !is_fresh(now, backup, MAX_BACKUP_AGE) => {
            problems.push(HealthProblem::BackupStale {
                age_secs: age(now, backup),
            });
        }
        Some(_) => {}
    }
    problems
}

/// Reads `meta` and builds the [`HealthReport`] for `now`.
///
/// # Errors
///
/// [`StorageError`] if `meta` cannot be read; the caller treats it as
/// unhealthy.
pub async fn check<S: Storage>(db: &S, now: DateTime<Utc>) -> Result<HealthReport, StorageError> {
    let mut conn = db.session().await?;
    let last_tick_at = conn.get_meta_time(MetaKey::LastTickAt).await?;
    let last_backup_at = conn.get_meta_time(MetaKey::LastBackupAt).await?;
    let last_backup_error = conn.get_meta(MetaKey::LastBackupError).await?;
    Ok(HealthReport::new(
        now,
        last_tick_at,
        last_backup_at,
        last_backup_error,
    ))
}

/// Lock-free in-memory counters since process start.
#[derive(Debug)]
pub struct ProcessMetrics {
    started_at: DateTime<Utc>,
    handler_panics: AtomicU64,
    chat_tick_panics: AtomicU64,
    auth_retry_later: AtomicU64,
    skipped_too_old: AtomicU64,
}

impl ProcessMetrics {
    /// Creates zeroed counters for a process started at `started_at`.
    pub fn new(started_at: DateTime<Utc>) -> Self {
        Self {
            started_at,
            handler_panics: AtomicU64::new(0),
            chat_tick_panics: AtomicU64::new(0),
            auth_retry_later: AtomicU64::new(0),
            skipped_too_old: AtomicU64::new(0),
        }
    }

    /// Process start; deliveries due before it are catch-ups outside the SLO.
    pub fn started_at(&self) -> DateTime<Utc> {
        self.started_at
    }

    /// Counts a `handler_panic` event.
    pub fn record_handler_panic(&self) {
        self.handler_panics.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a `chat_tick_panic` event.
    pub fn record_chat_tick_panic(&self) {
        self.chat_tick_panics.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts an `auth_retry_later` event (`getChatMember` failed).
    pub fn record_auth_retry_later(&self) {
        self.auth_retry_later.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts dates dropped as older than `catch_up_days`.
    pub fn record_skipped_too_old(&self, dates: u64) {
        self.skipped_too_old.fetch_add(dates, Ordering::Relaxed);
    }

    /// Current values with the rate limiter's `rate_limited` total.
    pub fn counters(&self, rate_limited: u64) -> ProcessCounters {
        ProcessCounters {
            started_at: self.started_at,
            handler_panics: self.handler_panics.load(Ordering::Relaxed),
            chat_tick_panics: self.chat_tick_panics.load(Ordering::Relaxed),
            rate_limited,
            auth_retry_later: self.auth_retry_later.load(Ordering::Relaxed),
            skipped_too_old: self.skipped_too_old.load(Ordering::Relaxed),
        }
    }
}

/// Snapshot of the in-memory counters since start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessCounters {
    /// Start time of the process.
    pub started_at: DateTime<Utc>,
    /// `handler_panic` events.
    pub handler_panics: u64,
    /// `chat_tick_panic` events.
    pub chat_tick_panics: u64,
    /// `rate_limited` events.
    pub rate_limited: u64,
    /// `auth_retry_later` events.
    pub auth_retry_later: u64,
    /// Dates of `skipped_too_old` events.
    pub skipped_too_old: u64,
}

/// Chats by state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatCounts {
    /// Active chats with reminders on.
    pub active: u64,
    /// Active chats with reminders off or never set.
    pub disabled: u64,
    /// Chats the bot was removed from.
    pub bot_removed: u64,
    /// Groups migrated to a supergroup.
    pub migrated: u64,
}

/// Birthday records by status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordCounts {
    /// Every record.
    pub total: u64,
    /// Records with status `needs_review`.
    pub needs_review: u64,
}

/// Deliveries of the last [`STATUS_WINDOW`].
///
/// The lag covers only deliveries due after the process start; earlier ones
/// are catch-ups after downtime, outside the SLO.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeliveryStats {
    /// Sent deliveries.
    pub sent: u64,
    /// Waiting for a retry or still sending.
    pub retry: u64,
    /// Failed deliveries.
    pub failed: u64,
    /// Sent deliveries due before the process start.
    pub catch_up: u64,
    /// p95 lag in seconds (nearest rank).
    pub lag_p95_secs: Option<i64>,
    /// Maximum lag in seconds.
    pub lag_max_secs: Option<i64>,
    /// Deliveries with a lag above [`DELIVERY_LAG_SLO`].
    pub late: u64,
}

/// Aggregates of `/status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// Time of the report.
    pub generated_at: DateTime<Utc>,
    /// Version of the binary.
    pub version: &'static str,
    /// Chats by state.
    pub chats: ChatCounts,
    /// Records.
    pub records: RecordCounts,
    /// Deliveries of the last 24 h.
    pub deliveries: DeliveryStats,
    /// Database size in bytes.
    pub db_bytes: u64,
    /// Health verdict from `meta`.
    pub health: HealthReport,
    /// In-memory counters since start.
    pub process: ProcessCounters,
}

impl fmt::Display for StatusReport {
    /// A fixed set of lines without personal data.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let chats = &self.chats;
        let deliveries = &self.deliveries;
        let process = &self.process;
        writeln!(f, "Birthday Bot {}", self.version)?;
        writeln!(f, "health: {}", self.health)?;
        writeln!(
            f,
            "chats: active {}, disabled {}, bot_removed {}, migrated {}",
            chats.active, chats.disabled, chats.bot_removed, chats.migrated
        )?;
        writeln!(
            f,
            "records: {}, needs_review {}",
            self.records.total, self.records.needs_review
        )?;
        writeln!(
            f,
            "deliveries 24h: sent {}, retry {}, failed {}",
            deliveries.sent, deliveries.retry, deliveries.failed
        )?;
        write!(f, "delivery lag 24h: ")?;
        match (deliveries.lag_p95_secs, deliveries.lag_max_secs) {
            (Some(p95), Some(max)) => write!(f, "p95 {p95}s, max {max}s")?,
            _ => f.write_str("no data")?,
        }
        writeln!(
            f,
            ", over {}s: {}, catch-up {}",
            DELIVERY_LAG_SLO.num_seconds(),
            deliveries.late,
            deliveries.catch_up
        )?;
        writeln!(f, "last tick: {}", OptionalTime(self.health.last_tick_at))?;
        writeln!(
            f,
            "last backup: {}",
            OptionalTime(self.health.last_backup_at)
        )?;
        writeln!(f, "database: {} bytes", self.db_bytes)?;
        writeln!(
            f,
            "since start ({}s): handler panics {}, chat tick panics {}, \
             rate limited {}, rights check failed {}, skipped too old {}",
            age(self.generated_at, process.started_at),
            process.handler_panics,
            process.chat_tick_panics,
            process.rate_limited,
            process.auth_retry_later,
            process.skipped_too_old
        )?;
        write!(f, "time: {}", self.generated_at.format(TIME_FORMAT))
    }
}

/// Outcome of `/backup`: file name, size and rotation count, or an error
/// code; never the directory path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupReport {
    /// The snapshot was written.
    Done {
        /// Snapshot file name.
        file_name: String,
        /// Size in bytes.
        bytes: u64,
        /// Old snapshots removed by rotation.
        removed: usize,
    },
    /// Snapshot failed.
    Failed {
        /// Stable error code.
        code: &'static str,
    },
    /// No backup owner task in this process.
    Unavailable,
}

impl BackupReport {
    /// Builds the report from a snapshot outcome.
    pub fn from_outcome(outcome: Result<&Snapshot, &BackupError>) -> Self {
        match outcome {
            Ok(snapshot) => Self::Done {
                file_name: sanitize_code(&snapshot.file_name()),
                bytes: snapshot.bytes,
                removed: snapshot.removed,
            },
            Err(error) => Self::Failed { code: error.code() },
        }
    }
}

impl fmt::Display for BackupReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Done {
                file_name,
                bytes,
                removed,
            } => write!(
                f,
                "backup done: {file_name}, {bytes} bytes, old snapshots removed: {removed}"
            ),
            Self::Failed { code } => write!(f, "backup failed: {code}"),
            Self::Unavailable => f.write_str("backup failed: backup task is not running"),
        }
    }
}

/// Optional timestamp shown as "never" when absent.
struct OptionalTime(Option<DateTime<Utc>>);

impl fmt::Display for OptionalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(time) => write!(f, "{}", time.format(TIME_FORMAT)),
            None => f.write_str("never"),
        }
    }
}

fn to_count(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

async fn count_chats(conn: &mut impl StatsRepository) -> Result<ChatCounts, StorageError> {
    let counts = conn.count_chats_by_status().await?;
    Ok(ChatCounts {
        active: to_count(counts.active),
        disabled: to_count(counts.disabled),
        bot_removed: to_count(counts.bot_removed),
        migrated: to_count(counts.migrated),
    })
}

async fn count_records(conn: &mut impl StatsRepository) -> Result<RecordCounts, StorageError> {
    let totals = conn.count_birthday_totals().await?;
    Ok(RecordCounts {
        total: to_count(totals.total),
        needs_review: to_count(totals.needs_review),
    })
}

/// p95 by the nearest-rank method over sorted `lags`.
fn percentile_95(sorted: &[i64]) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    // rank = ceil(0.95 × n), 1-based.
    let rank = sorted.len().saturating_mul(95).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

async fn collect_delivery_stats(
    conn: &mut impl StatsRepository,
    since: DateTime<Utc>,
    started_at: DateTime<Utc>,
) -> Result<DeliveryStats, StorageError> {
    let counts = conn.count_deliveries_since(since, started_at).await?;
    let mut lags = conn.list_delivery_lags_since(since, started_at).await?;
    lags.sort_unstable();
    let slo = DELIVERY_LAG_SLO.num_seconds();
    let late = lags.iter().filter(|lag| **lag > slo).count();
    Ok(DeliveryStats {
        sent: to_count(counts.sent),
        retry: to_count(counts.retry),
        failed: to_count(counts.failed),
        catch_up: to_count(counts.catch_up),
        lag_p95_secs: percentile_95(&lags),
        lag_max_secs: lags.last().copied(),
        late: u64::try_from(late).unwrap_or(u64::MAX),
    })
}

/// Collects the `/status` aggregates at `now`; holds at most one connection
/// at a time.
///
/// # Errors
///
/// [`StorageError`] if a query fails or `meta` holds a corrupt value.
pub async fn collect_status<S: Storage>(
    db: &S,
    now: DateTime<Utc>,
    process: ProcessCounters,
) -> Result<StatusReport, StorageError> {
    let db_bytes = db.size_bytes().await?;
    let mut conn = db.session().await?;
    let chats = count_chats(&mut conn).await?;
    let records = count_records(&mut conn).await?;
    let deliveries =
        collect_delivery_stats(&mut conn, now - STATUS_WINDOW, process.started_at).await?;
    let last_tick_at = conn.get_meta_time(MetaKey::LastTickAt).await?;
    let last_backup_at = conn.get_meta_time(MetaKey::LastBackupAt).await?;
    let last_backup_error = conn.get_meta(MetaKey::LastBackupError).await?;
    drop(conn);
    Ok(StatusReport {
        generated_at: now,
        version: VERSION,
        chats,
        records,
        deliveries,
        db_bytes,
        health: HealthReport::new(now, last_tick_at, last_backup_at, last_backup_error),
        process,
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use proptest::prelude::*;

    use super::*;
    use crate::storage::sqlite::SqliteStorage;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 14, 12, 0, 0).unwrap()
    }

    fn minutes(m: i64) -> TimeDelta {
        TimeDelta::minutes(m)
    }

    #[test]
    fn fresh_tick_and_backup_are_healthy() {
        let report = HealthReport::new(
            now(),
            Some(now() - minutes(1)),
            Some(now() - TimeDelta::hours(3)),
            None,
        );
        assert!(report.is_healthy());
        assert_eq!(report.to_string(), "ok; tick 60s ago; backup 10800s ago");
    }

    #[test]
    fn tick_4_minutes_ago_is_unhealthy() {
        let problems = evaluate(now(), Some(now() - minutes(4)), Some(now()));
        assert_eq!(problems, vec![HealthProblem::TickStale { age_secs: 240 }]);
    }

    #[test]
    fn tick_exactly_3_minutes_ago_is_healthy() {
        assert!(evaluate(now(), Some(now() - minutes(3)), Some(now())).is_empty());
        let just_over = now() - minutes(3) - TimeDelta::seconds(1);
        assert_eq!(
            evaluate(now(), Some(just_over), Some(now())),
            vec![HealthProblem::TickStale { age_secs: 181 }]
        );
    }

    #[test]
    fn backup_27_hours_ago_is_unhealthy() {
        let problems = evaluate(now(), Some(now()), Some(now() - TimeDelta::hours(27)));
        assert_eq!(
            problems,
            vec![HealthProblem::BackupStale {
                age_secs: 27 * 3600
            }]
        );
    }

    #[test]
    fn backup_exactly_26_hours_ago_is_healthy() {
        assert!(evaluate(now(), Some(now()), Some(now() - TimeDelta::hours(26))).is_empty());
    }

    #[test]
    fn missing_values_are_unhealthy() {
        assert_eq!(
            evaluate(now(), None, None),
            vec![HealthProblem::TickMissing, HealthProblem::BackupMissing]
        );
        let report = HealthReport::new(now(), None, Some(now()), None);
        assert!(!report.is_healthy());
        assert_eq!(report.to_string(), "unhealthy; tick: never");
    }

    #[test]
    fn values_far_in_the_future_are_stale() {
        let problems = evaluate(
            now(),
            Some(now() + minutes(10)),
            Some(now() + TimeDelta::hours(30)),
        );
        assert_eq!(
            problems,
            vec![
                HealthProblem::TickStale { age_secs: -600 },
                HealthProblem::BackupStale {
                    age_secs: -30 * 3600
                },
            ]
        );
        // Small clock skew is tolerated.
        assert!(evaluate(now(), Some(now() + minutes(1)), Some(now() + minutes(1))).is_empty());
    }

    #[test]
    fn backup_error_is_reported_but_not_fatal() {
        let report = HealthReport::new(
            now(),
            Some(now()),
            Some(now() - TimeDelta::hours(1)),
            Some("backup.vacuum_sql".to_owned()),
        );
        assert!(report.is_healthy());
        assert!(report
            .to_string()
            .ends_with("; last backup error: backup.vacuum_sql"));
    }

    #[test]
    fn backup_error_code_is_sanitized() {
        let report = HealthReport::new(
            now(),
            None,
            None,
            Some(format!("Иван\n{}", "x".repeat(200))),
        );
        let code = report.last_backup_error.unwrap();
        assert_eq!(code, "x".repeat(MAX_ERROR_CODE_LEN));
    }

    #[test]
    fn stale_report_lists_every_problem() {
        let report = HealthReport::new(
            now(),
            Some(now() - minutes(4)),
            Some(now() - TimeDelta::hours(27)),
            None,
        );
        assert_eq!(
            report.to_string(),
            "unhealthy; tick: stale, 240s ago (limit 180s); \
             backup: stale, 97200s ago (limit 93600s)"
        );
    }

    #[tokio::test]
    async fn check_reads_meta() {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let report = check(&db, now()).await.unwrap();
        assert_eq!(
            report.problems,
            vec![HealthProblem::TickMissing, HealthProblem::BackupMissing]
        );
        {
            let mut conn = db.session().await.unwrap();
            conn.set_meta_time(MetaKey::LastTickAt, now() - minutes(1))
                .await
                .unwrap();
            conn.set_meta_time(MetaKey::LastBackupAt, now() - TimeDelta::hours(2))
                .await
                .unwrap();
            conn.set_meta(MetaKey::LastBackupError, "backup.rename")
                .await
                .unwrap();
        }
        let report = check(&db, now()).await.unwrap();
        assert!(report.is_healthy());
        assert_eq!(report.last_tick_at, Some(now() - minutes(1)));
        assert_eq!(report.last_backup_at, Some(now() - TimeDelta::hours(2)));
        assert_eq!(report.last_backup_error.as_deref(), Some("backup.rename"));
    }

    #[tokio::test]
    async fn check_fails_on_corrupt_meta_or_missing_schema() {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        assert!(check(&db, now()).await.is_err());
        db.migrate().await.unwrap();
        {
            let mut conn = db.session().await.unwrap();
            conn.set_meta(MetaKey::LastTickAt, "soon").await.unwrap();
        }
        assert!(matches!(
            check(&db, now()).await,
            Err(StorageError::CorruptValue { .. })
        ));
    }

    proptest! {
        #[test]
        fn verdict_matches_thresholds(
            tick_age in -1_000i64..1_000,
            backup_age in -200_000i64..200_000,
        ) {
            let tick = now() - TimeDelta::seconds(tick_age);
            let backup = now() - TimeDelta::seconds(backup_age);
            let healthy = evaluate(now(), Some(tick), Some(backup)).is_empty();
            let expected = tick_age.abs() <= MAX_TICK_AGE.num_seconds()
                && backup_age.abs() <= MAX_BACKUP_AGE.num_seconds();
            prop_assert_eq!(healthy, expected);
        }
    }
}

/// Synthetic `/status` fixture; every id is distinctive, so a test can
/// assert that none of them leaks into a report.
#[cfg(test)]
pub mod fixture {
    use chrono::{DateTime, TimeDelta, Utc};

    use crate::storage::sqlite::SqliteStorage;

    /// Chat ids: private chats (= user ids), groups, a migrated group and its
    /// target.
    pub const CHAT_IDS: [i64; 7] = [
        734_512_901,
        734_512_902,
        -1_001_234_567_890,
        -1_001_234_567_891,
        -4_321_987,
        -555_123_456,
        -1_009_876_543_210,
    ];

    /// User ids (`created_by` of records).
    pub const USER_IDS: [i64; 2] = [918_273_645, 918_273_646];

    /// Record names; must never appear in a report.
    pub const NAMES: [&str; 2] = ["Qwzxv Jkplm", "Vbnrt Ghjsd"];

    async fn chat(
        db: &SqliteStorage,
        id: i64,
        status: &str,
        enabled: Option<i64>,
        migrated_to: Option<i64>,
    ) {
        let kind = if id > 0 { "private" } else { "supergroup" };
        sqlx::query(
            "INSERT INTO chats (chat_id, kind, status, notifications_enabled, migrated_to, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, 0, 0)",
        )
        .bind(id)
        .bind(kind)
        .bind(status)
        .bind(enabled)
        .bind(migrated_to)
        .execute(db.pool())
        .await
        .unwrap();
    }

    /// `(chat, slot, due_at, sent_at, status, updated_at)` of a delivery.
    type DeliveryRow<'a> = (i64, &'a str, i64, Option<i64>, &'a str, i64);

    /// Fills `db` (migrated) relative to `now`, with the process started
    /// at `started_at` (between `now − 24 h` and `now`):
    ///
    /// - chats: active 2 (one private, one group), disabled 2 (off and
    ///   never set), bot_removed 1, migrated 1 (+ its target, active);
    /// - records: 5, of them 2 `needs_review`;
    /// - deliveries in 24 h: sent 4 (lags 10, 30, 200 s after start, one
    ///   catch-up due before start), retry 1, sending 1, failed 1; older
    ///   than 24 h: sent 1, failed 1.
    pub async fn seed(db: &SqliteStorage, now: DateTime<Utc>, started_at: DateTime<Utc>) {
        let [p1, p2, g1, g2, g3, old, new] = CHAT_IDS;
        chat(db, p1, "active", Some(1), None).await;
        chat(db, g1, "active", Some(0), None).await;
        chat(db, g2, "active", None, None).await;
        chat(db, p2, "bot_removed", Some(1), None).await;
        chat(db, old, "migrated", Some(1), Some(new)).await;
        chat(db, new, "active", Some(1), None).await;
        chat(db, g3, "active", Some(1), None).await;
        // Records: 3 ok, 2 needs_review.
        for (i, (chat, status)) in [
            (p1, "ok"),
            (g1, "ok"),
            (new, "ok"),
            (new, "needs_review"),
            (g3, "needs_review"),
        ]
        .into_iter()
        .enumerate()
        {
            let name = NAMES[i % NAMES.len()];
            let review = (status == "needs_review").then_some("date_invalid");
            let (day, month) = if status == "ok" {
                (Some(i64::try_from(i).unwrap() + 1), Some(3))
            } else {
                (None, None)
            };
            sqlx::query(
                "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, status, \
                 review_reason, date_set_at, created_by, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 'input', ?, ?, 0, ?, 0, 0)",
            )
            .bind(chat)
            .bind(name)
            .bind(name.to_lowercase())
            .bind(day)
            .bind(month)
            .bind(status)
            .bind(review)
            .bind(USER_IDS[i % USER_IDS.len()])
            .execute(db.pool())
            .await
            .unwrap();
        }
        let ts = |delta: TimeDelta| (now + delta).timestamp();
        let start = started_at.timestamp();
        let hour = TimeDelta::hours(1);
        let rows: [DeliveryRow<'_>; 9] = [
            (
                p1,
                "2026-03-01",
                start + 60,
                Some(start + 70),
                "sent",
                start + 70,
            ),
            (
                g1,
                "2026-03-02",
                start + 120,
                Some(start + 150),
                "sent",
                start + 150,
            ),
            (
                g3,
                "2026-03-03",
                start + 180,
                Some(start + 380),
                "sent",
                start + 380,
            ),
            (
                new,
                "2026-03-04",
                start - 600,
                Some(start + 5),
                "sent",
                start + 5,
            ),
            (p1, "2026-03-05", ts(-hour), None, "retry", ts(-hour)),
            (g1, "2026-03-06", ts(-hour), None, "sending", ts(-hour)),
            (g3, "2026-03-07", ts(-hour), None, "failed", ts(-hour)),
            (
                p1,
                "2026-02-01",
                ts(-hour * 30),
                Some(ts(-hour * 30)),
                "sent",
                ts(-hour * 30),
            ),
            (
                g1,
                "2026-02-02",
                ts(-hour * 30),
                None,
                "failed",
                ts(-hour * 30),
            ),
        ];
        for (chat, slot, due, sent, status, updated) in rows {
            sqlx::query(
                "INSERT INTO deliveries (chat_id, slot_date, due_at, sent_at, status, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(chat)
            .bind(slot)
            .bind(due)
            .bind(sent)
            .bind(status)
            .bind(due)
            .bind(updated)
            .execute(db.pool())
            .await
            .unwrap();
        }
    }
}

#[cfg(test)]
mod status_tests {
    use std::path::PathBuf;

    use chrono::TimeZone;

    use super::*;
    use crate::ops::backup::BackupStep;
    use crate::storage::sqlite::SqliteStorage;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 14, 12, 0, 0).unwrap()
    }

    fn started() -> DateTime<Utc> {
        now() - TimeDelta::hours(6)
    }

    async fn seeded() -> SqliteStorage {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        fixture::seed(&db, now(), started()).await;
        db
    }

    fn counters() -> ProcessCounters {
        let metrics = ProcessMetrics::new(started());
        metrics.record_handler_panic();
        metrics.record_chat_tick_panic();
        metrics.record_chat_tick_panic();
        metrics.record_auth_retry_later();
        metrics.record_skipped_too_old(3);
        metrics.counters(7)
    }

    #[tokio::test]
    async fn status_aggregates_chats_records_and_deliveries() {
        let db = seeded().await;
        {
            let mut conn = db.session().await.unwrap();
            conn.set_meta_time(MetaKey::LastTickAt, now() - TimeDelta::seconds(30))
                .await
                .unwrap();
            conn.set_meta_time(MetaKey::LastBackupAt, now() - TimeDelta::hours(2))
                .await
                .unwrap();
        }
        let report = collect_status(&db, now(), counters()).await.unwrap();
        assert_eq!(
            report.chats,
            ChatCounts {
                active: 3,
                disabled: 2,
                bot_removed: 1,
                migrated: 1
            }
        );
        assert_eq!(
            report.records,
            RecordCounts {
                total: 5,
                needs_review: 2
            }
        );
        assert_eq!(
            report.deliveries,
            DeliveryStats {
                sent: 4,
                retry: 2,
                failed: 1,
                catch_up: 1,
                lag_p95_secs: Some(200),
                lag_max_secs: Some(200),
                late: 1,
            }
        );
        assert!(report.db_bytes > 0);
        assert_eq!(report.version, env!("CARGO_PKG_VERSION"));
        assert!(report.health.is_healthy());
        assert_eq!(
            report.health.last_tick_at,
            Some(now() - TimeDelta::seconds(30))
        );
        assert_eq!(report.process.handler_panics, 1);
        assert_eq!(report.process.chat_tick_panics, 2);
        assert_eq!(report.process.rate_limited, 7);
        assert_eq!(report.process.auth_retry_later, 1);
        assert_eq!(report.process.skipped_too_old, 3);

        let text = report.to_string();
        for line in [
            "chats: active 3, disabled 2, bot_removed 1, migrated 1",
            "records: 5, needs_review 2",
            "deliveries 24h: sent 4, retry 2, failed 1",
            "delivery lag 24h: p95 200s, max 200s, over 120s: 1, catch-up 1",
            "last tick: 2026-03-14 11:59:30 UTC",
            "last backup: 2026-03-14 10:00:00 UTC",
            "since start (21600s): handler panics 1, chat tick panics 2, \
             rate limited 7, rights check failed 1, skipped too old 3",
            "health: ok; tick 30s ago; backup 7200s ago",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(text.starts_with(&format!("Birthday Bot {VERSION}\n")));
        assert!(text.contains(&format!("database: {} bytes", report.db_bytes)));
    }

    #[tokio::test]
    async fn status_text_has_no_ids_or_names_from_fixture() {
        let db = seeded().await;
        let text = collect_status(&db, now(), counters())
            .await
            .unwrap()
            .to_string();
        for id in fixture::CHAT_IDS.iter().chain(fixture::USER_IDS.iter()) {
            assert!(!text.contains(&id.to_string()), "{id} leaked:\n{text}");
            assert!(
                !text.contains(&id.unsigned_abs().to_string()),
                "{id} leaked:\n{text}"
            );
        }
        for name in fixture::NAMES {
            assert!(!text.contains(name), "{text}");
            assert!(!text.contains(&name.to_lowercase()), "{text}");
        }
    }

    #[tokio::test]
    async fn empty_database_reports_zeros_and_never() {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let report = collect_status(&db, now(), ProcessMetrics::new(now()).counters(0))
            .await
            .unwrap();
        assert_eq!(report.chats, ChatCounts::default());
        assert_eq!(report.records, RecordCounts::default());
        assert_eq!(report.deliveries, DeliveryStats::default());
        let text = report.to_string();
        assert!(text.contains("delivery lag 24h: no data, over 120s: 0, catch-up 0"));
        assert!(text.contains("last tick: never"));
        assert!(text.contains("last backup: never"));
        assert!(text.contains("health: unhealthy; tick: never; backup: never"));
    }

    #[tokio::test]
    async fn status_fails_without_schema() {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        assert!(
            collect_status(&db, now(), ProcessMetrics::new(now()).counters(0))
                .await
                .is_err()
        );
    }

    #[test]
    fn status_text_fits_one_message_with_extreme_values() {
        let max = u64::MAX;
        let report = StatusReport {
            generated_at: now(),
            version: VERSION,
            chats: ChatCounts {
                active: max,
                disabled: max,
                bot_removed: max,
                migrated: max,
            },
            records: RecordCounts {
                total: max,
                needs_review: max,
            },
            deliveries: DeliveryStats {
                sent: max,
                retry: max,
                failed: max,
                catch_up: max,
                lag_p95_secs: Some(i64::MIN),
                lag_max_secs: Some(i64::MAX),
                late: max,
            },
            db_bytes: max,
            health: HealthReport::new(
                now(),
                Some(now() - TimeDelta::days(3650)),
                None,
                Some("x".repeat(10_000)),
            ),
            process: ProcessCounters {
                started_at: now() - TimeDelta::days(3650),
                handler_panics: max,
                chat_tick_panics: max,
                rate_limited: max,
                auth_retry_later: max,
                skipped_too_old: max,
            },
        };
        let text = report.to_string();
        assert!(text.chars().count() < 1_500, "{}", text.chars().count());
        assert_eq!(text.lines().count(), 11);
    }

    #[test]
    fn p95_is_nearest_rank() {
        assert_eq!(percentile_95(&[]), None);
        assert_eq!(percentile_95(&[5]), Some(5));
        let lags: Vec<i64> = (1..=100).collect();
        assert_eq!(percentile_95(&lags), Some(95));
        let lags: Vec<i64> = (1..=20).collect();
        assert_eq!(percentile_95(&lags), Some(19));
        assert_eq!(percentile_95(&[1, 2, 3]), Some(3));
    }

    #[test]
    fn process_metrics_count_from_zero() {
        let metrics = ProcessMetrics::new(started());
        assert_eq!(
            metrics.counters(0),
            ProcessCounters {
                started_at: started(),
                handler_panics: 0,
                chat_tick_panics: 0,
                rate_limited: 0,
                auth_retry_later: 0,
                skipped_too_old: 0,
            }
        );
        assert_eq!(metrics.started_at(), started());
        for _ in 0..3 {
            metrics.record_auth_retry_later();
        }
        assert_eq!(metrics.counters(0).auth_retry_later, 3);
        metrics.record_skipped_too_old(2);
        metrics.record_skipped_too_old(1);
        assert_eq!(metrics.counters(0).skipped_too_old, 3);
    }

    #[test]
    fn backup_report_shows_file_name_only() {
        let snapshot = Snapshot {
            path: PathBuf::from("/var/lib/secret-dir/backups/bot-20260314-120000.sqlite"),
            taken_at: now(),
            bytes: 4096,
            removed: 2,
        };
        let text = BackupReport::from_outcome(Ok(&snapshot)).to_string();
        assert_eq!(
            text,
            "backup done: bot-20260314-120000.sqlite, 4096 bytes, old snapshots removed: 2"
        );
        assert!(!text.contains("secret-dir"));
        let error = BackupError::Io {
            step: BackupStep::Vacuum,
            source: std::io::Error::other("disk full at /var/lib/secret-dir"),
        };
        let text = BackupReport::from_outcome(Err(&error)).to_string();
        assert_eq!(text, "backup failed: backup.vacuum");
        assert_eq!(
            BackupReport::Unavailable.to_string(),
            "backup failed: backup task is not running"
        );
    }
}
