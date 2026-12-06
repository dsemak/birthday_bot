//! Retention and periodic maintenance: purges of expired dialogs, removed
//! chats and old journal rows, the daily backup, rate limiter pruning and
//! maintainer alerts.
//!
//! [`Maintenance`] runs as its own task beside the scheduler, so a slow
//! snapshot never delays a delivery. Alerts are throttled to one per
//! [`ALERT_INTERVAL`], also across restarts.

use std::fmt;
use std::future::Future;
use std::num::NonZeroU32;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures_util::FutureExt;
use teloxide::types::ChatId;

use crate::clock::{Clock, SharedClock};
use crate::config::{RetentionConfig, TimeOfDay};
use crate::ops::backup::{self, BackupError, BackupHandle, BackupReason};
use crate::ops::health::{DELIVERY_LAG_SLO, MAX_BACKUP_AGE};
use crate::rate_limit::RateLimiter;
use crate::storage::meta::MetaKey;
use crate::storage::{
    change_log, ChangeLogRepository, ChatRepository, DialogRepository, MetaRepository,
    StatsRepository, Storage, StorageError, Transaction,
};
use crate::telegram::{Html, SendOptions, SharedTelegram};

/// How often expired dialogs are purged.
const DIALOG_PURGE_INTERVAL: Duration = Duration::from_secs(600);

/// How often removed chats and old journal rows are purged; terms are in
/// days, so hourly is precise enough.
const DATA_PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Minimum time between maintainer alerts; also the measured window.
const ALERT_INTERVAL: TimeDelta = TimeDelta::hours(1);

/// How often degradation is evaluated; the check scans `deliveries`.
const ALERT_CHECK_INTERVAL: TimeDelta = TimeDelta::minutes(5);

/// `last_error` of a gone chat; shown apart because it is usually not a bug.
const CHAT_GONE_ERROR: &str = "chat_gone";

/// Maximum length of an error code shown in an alert.
const MAX_CODE_LEN: usize = 32;

// ---- Retention ----

/// Removes dialogs expired at `now` in one transaction; logs only the
/// count.
async fn purge_expired_dialogs<S: Storage>(
    db: &S,
    now: DateTime<Utc>,
) -> Result<u64, StorageError> {
    let mut tx = db.begin().await?;
    let removed = tx.delete_expired_dialogs(now).await?;
    Transaction::commit(tx).await?;
    if removed > 0 {
        tracing::info!(event = "dialogs_purged", removed, "expired dialogs purged");
    } else {
        tracing::debug!(event = "dialogs_purged", removed, "no expired dialogs");
    }
    Ok(removed)
}

/// One dialog purge pass; a failure is logged and returned, and the caller
/// retries on the next interval.
pub async fn purge_dialogs_tick<S: Storage>(
    db: &S,
    clock: &dyn Clock,
) -> Result<u64, StorageError> {
    let result = purge_expired_dialogs(db, clock.now_utc()).await;
    if let Err(error) = &result {
        tracing::warn!(
            event = "dialogs_purge_failed",
            error_code = error.context(),
            "expired dialogs purge failed"
        );
    }
    result
}

/// Chats whose status changed strictly before this are removed: with 30
/// days the data is kept for 30 full days.
fn removed_chat_cutoff(now: DateTime<Utc>, removed_chat_days: NonZeroU32) -> DateTime<Utc> {
    // `DateTime - TimeDelta` panics on overflow; an out-of-range term removes
    // nothing.
    now.checked_sub_signed(TimeDelta::days(i64::from(removed_chat_days.get())))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

/// Deletes chats in `bot_removed` or `migrated` past the retention term,
/// with everything they own (`ON DELETE CASCADE`), then scrubs the deleted
/// rows from the database's side files.
///
/// Condition and delete are one statement, so a chat that re-added the bot
/// concurrently is never removed.
async fn purge_removed_chats<S: Storage>(
    db: &S,
    now: DateTime<Utc>,
    removed_chat_days: NonZeroU32,
) -> Result<u64, StorageError> {
    let cutoff = removed_chat_cutoff(now, removed_chat_days);
    let mut tx = db.begin().await?;
    let removed = tx.delete_removed_chats(cutoff).await?;
    Transaction::commit(tx).await?;
    if !removed.is_empty() {
        db.scrub_deleted().await;
    }
    for chat in &removed {
        tracing::info!(
            event = "removed_chat_purged",
            chat_id = chat.chat_id,
            status = chat.status.as_str(),
            "chat data removed by retention"
        );
    }
    Ok(u64::try_from(removed.len()).unwrap_or(u64::MAX))
}

/// Deletes journal rows older than [`change_log::RETENTION_DAYS`] days.
async fn purge_old_change_log<S: Storage>(db: &S, now: DateTime<Utc>) -> Result<u64, StorageError> {
    let mut tx = db.begin().await?;
    let removed = tx
        .delete_changes_older_than(change_log::retention_cutoff(now))
        .await?;
    Transaction::commit(tx).await?;
    if removed > 0 {
        tracing::info!(
            event = "change_log_purged",
            count = removed,
            "old journal rows removed"
        );
    }
    Ok(removed)
}

// ---- Degradation and alerts ----

/// Backup problem reported to maintainers.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BackupProblem {
    /// Last snapshot attempt failed.
    Failed {
        /// Stable error code.
        code: String,
    },
    /// Last successful snapshot is older than [`MAX_BACKUP_AGE`].
    Stale {
        /// Age in whole hours.
        age_hours: i64,
    },
}

/// Degradation over the alert window.
#[derive(Clone, Default, PartialEq, Eq)]
struct Degradation {
    /// Deliveries that became `failed`.
    pub failed: u64,
    /// Of them, failed because the chat is gone.
    pub failed_chat_gone: u64,
    /// Deliveries sent that count for the SLO (catch-ups excluded).
    pub sent: u64,
    /// Of them, later than [`DELIVERY_LAG_SLO`].
    pub late: u64,
    /// Backup problems.
    pub backup: Vec<BackupProblem>,
}

impl Degradation {
    /// More than 1 % of deliveries were later than [`DELIVERY_LAG_SLO`].
    fn is_lag_above_slo(&self) -> bool {
        self.late > 0 && self.late.saturating_mul(100) > self.sent
    }

    /// Whether anything is worth an alert.
    fn is_degraded(&self) -> bool {
        self.failed > 0 || self.is_lag_above_slo() || !self.backup.is_empty()
    }
}

impl fmt::Debug for Degradation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Degradation")
            .field("failed", &self.failed)
            .field("failed_chat_gone", &self.failed_chat_gone)
            .field("sent", &self.sent)
            .field("late", &self.late)
            .field("backup", &self.backup.len())
            .finish()
    }
}

/// Maintainer alert text: fixed English lines with numbers and codes only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert(Degradation);

impl Alert {
    /// `None` unless `degradation` is worth an alert.
    fn from_degradation(degradation: Degradation) -> Option<Self> {
        degradation.is_degraded().then_some(Self(degradation))
    }

    fn degradation(&self) -> &Degradation {
        &self.0
    }
}

impl fmt::Display for Alert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let degradation = &self.0;
        let window = ALERT_INTERVAL.num_minutes();
        write!(f, "Birthday Bot: degradation (last {window} min)")?;
        if degradation.failed > 0 {
            write!(
                f,
                "\nfailed deliveries: {} (chat gone {})",
                degradation.failed, degradation.failed_chat_gone
            )?;
        }
        if degradation.is_lag_above_slo() {
            write!(
                f,
                "\ndelivery lag: {} of {} over {}s",
                degradation.late,
                degradation.sent,
                DELIVERY_LAG_SLO.num_seconds()
            )?;
        }
        for problem in &degradation.backup {
            match problem {
                BackupProblem::Failed { code } => write!(f, "\nbackup failed: {code}")?,
                BackupProblem::Stale { age_hours } => {
                    write!(f, "\nlast backup {age_hours}h ago")?;
                }
            }
        }
        write!(f, "\ndetails: /status")
    }
}

/// Whether an alert may be sent: none yet, the interval passed, or the last
/// one lies in the future (a wrong value never silences alerts).
fn is_alert_due(now: DateTime<Utc>, last_alert_at: Option<DateTime<Utc>>) -> bool {
    match last_alert_at {
        None => true,
        Some(last) => last > now || now.signed_duration_since(last) >= ALERT_INTERVAL,
    }
}

/// Restricts a database value to `[a-z0-9_]`, length-capped, before it goes
/// into a maintainer message.
fn sanitize_code(code: &str) -> String {
    let clean: String = code
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
        .take(MAX_CODE_LEN)
        .collect();
    if clean.is_empty() {
        "unknown".to_owned()
    } else {
        clean
    }
}

/// Measures the degradation in `(now − ALERT_INTERVAL, now]`.
///
/// `local_backup_failure` adds a failed daily request that never reached
/// `meta` (the owner is gone).
///
/// # Errors
///
/// [`StorageError`] if a query fails or `meta` holds a corrupt time.
async fn collect_degradation<S: Storage>(
    db: &S,
    now: DateTime<Utc>,
    started_at: DateTime<Utc>,
    local_backup_failure: Option<&'static str>,
) -> Result<Degradation, StorageError> {
    let mut conn = db.session().await?;
    let window = conn
        .count_deliveries_in_window(
            now - ALERT_INTERVAL,
            now,
            started_at,
            DELIVERY_LAG_SLO,
            CHAT_GONE_ERROR,
        )
        .await?;
    let last_backup_at = conn.get_meta_time(MetaKey::LastBackupAt).await?;
    let last_backup_error = conn.get_meta(MetaKey::LastBackupError).await?;
    drop(conn);

    let mut backup = Vec::new();
    if let Some(code) = last_backup_error {
        backup.push(BackupProblem::Failed {
            code: sanitize_code(&code),
        });
    } else if let Some(code) = local_backup_failure {
        backup.push(BackupProblem::Failed {
            code: sanitize_code(code),
        });
    }
    if let Some(last) = last_backup_at {
        let age = now.signed_duration_since(last);
        if age > MAX_BACKUP_AGE {
            backup.push(BackupProblem::Stale {
                age_hours: age.num_hours(),
            });
        }
    }
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(Degradation {
        failed: count(window.failed),
        failed_chat_gone: count(window.failed_chat_gone),
        sent: count(window.sent),
        late: count(window.late),
        backup,
    })
}

// ---- Maintenance task ----

/// Settings of [`Maintenance`].
#[derive(Clone)]
pub struct MaintenanceSettings {
    /// Term of removed chats.
    pub retention: RetentionConfig,
    /// `[backup] daily_at_utc`.
    pub daily_backup_at_utc: TimeOfDay,
    /// Maintainer user ids; empty turns alerts off.
    pub maintainers: Vec<u64>,
    /// Process start; deliveries due earlier are outside the lag SLO.
    pub started_at: DateTime<Utc>,
    /// Period of [`Maintenance::run`].
    pub tick: Duration,
}

impl fmt::Debug for MaintenanceSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MaintenanceSettings")
            .field("retention", &self.retention)
            .field("daily_backup_at_utc", &self.daily_backup_at_utc)
            .field("maintainers", &self.maintainers.len())
            .field("started_at", &self.started_at)
            .field("tick", &self.tick)
            .finish()
    }
}

/// Daily backup step of one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupTick {
    /// No backup owner in this process.
    Disabled,
    /// No snapshot is due.
    NotDue,
    /// A daily snapshot was written.
    Done,
    /// The daily snapshot failed with this code.
    Failed(&'static str),
    /// `meta` could not be read; nothing was requested.
    Skipped,
}

/// Outcome of one [`Maintenance::tick`]; `None` means the step did not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    /// Expired dialogs removed.
    pub dialogs_purged: Option<u64>,
    /// Removed chats deleted.
    pub chats_purged: Option<u64>,
    /// Journal rows deleted.
    pub change_log_purged: Option<u64>,
    /// Daily backup step.
    pub backup: BackupTick,
    /// Maintainers the alert reached in this tick.
    pub alerts_sent: usize,
    /// Rate limiter keys left after pruning.
    pub rate_limit_keys: Option<usize>,
}

/// In-memory state of the task.
#[derive(Debug, Default)]
struct MaintenanceState {
    last_dialog_purge: Option<DateTime<Utc>>,
    last_data_purge: Option<DateTime<Utc>>,
    last_backup_failure: Option<(DateTime<Utc>, &'static str)>,
    last_alert_check: Option<DateTime<Utc>>,
    last_alert: Option<DateTime<Utc>>,
}

/// Whether an interval step is due: never run, interval passed, or the
/// clock went back.
fn is_interval_due(now: DateTime<Utc>, last: Option<DateTime<Utc>>, interval: TimeDelta) -> bool {
    match last {
        None => true,
        Some(last) => last > now || now.signed_duration_since(last) >= interval,
    }
}

/// Runs one step, turning a panic into `None` and a log record without the
/// payload.
async fn run_guarded<F, T>(step: &'static str, future: F) -> Option<T>
where
    F: Future<Output = T>,
{
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(value) => Some(value),
        Err(_payload) => {
            tracing::error!(
                event = "maintenance_panic",
                step,
                "panic in a maintenance step"
            );
            None
        }
    }
}

/// Periodic maintenance task.
#[derive(Debug)]
pub struct Maintenance<S> {
    db: S,
    clock: SharedClock,
    telegram: SharedTelegram,
    backup: Option<BackupHandle>,
    rate_limit: Option<Arc<RateLimiter>>,
    settings: MaintenanceSettings,
    state: MaintenanceState,
}

impl<S: Storage> Maintenance<S> {
    /// Creates the task; without `backup` the daily snapshot is skipped.
    pub fn new(
        db: S,
        clock: SharedClock,
        telegram: SharedTelegram,
        backup: Option<BackupHandle>,
        settings: MaintenanceSettings,
    ) -> Self {
        Self {
            db,
            clock,
            telegram,
            backup,
            rate_limit: None,
            settings,
            state: MaintenanceState::default(),
        }
    }

    /// Prunes idle keys of `limiter` on every tick.
    pub fn with_rate_limit(mut self, limiter: Arc<RateLimiter>) -> Self {
        self.rate_limit = Some(limiter);
        self
    }

    /// Ticks until `shutdown` resolves; a tick in progress is abandoned, while
    /// a requested snapshot is still finished by the backup owner.
    pub async fn run<F>(mut self, shutdown: F)
    where
        F: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                _ = self.tick() => {}
            }
            tokio::select! {
                biased;
                () = &mut shutdown => break,
                () = tokio::time::sleep(self.settings.tick) => {}
            }
        }
        tracing::info!(event = "maintenance_stopped", "maintenance task stopped");
    }

    /// One maintenance pass. Steps are independent and panic-isolated: a
    /// failure is logged and the next step still runs.
    pub async fn tick(&mut self) -> TickReport {
        let now = self.clock.now_utc();
        let dialogs_purged = run_guarded("dialogs", self.dialogs_step(now))
            .await
            .flatten();
        let (chats_purged, change_log_purged) = run_guarded("data", self.data_step(now))
            .await
            .unwrap_or((None, None));
        let backup = run_guarded("backup", self.backup_step())
            .await
            .unwrap_or(BackupTick::Skipped);
        let alerts_sent = run_guarded("alert", self.alert_step()).await.unwrap_or(0);
        let rate_limit_keys = self.rate_limit_step();
        TickReport {
            dialogs_purged,
            chats_purged,
            change_log_purged,
            backup,
            alerts_sent,
            rate_limit_keys,
        }
    }

    fn rate_limit_step(&self) -> Option<usize> {
        let limiter = self.rate_limit.as_ref()?;
        limiter.retain_recent();
        Some(limiter.tracked_keys())
    }

    async fn dialogs_step(&mut self, now: DateTime<Utc>) -> Option<u64> {
        let interval = TimeDelta::from_std(DIALOG_PURGE_INTERVAL).unwrap_or(TimeDelta::MAX);
        if !is_interval_due(now, self.state.last_dialog_purge, interval) {
            return None;
        }
        self.state.last_dialog_purge = Some(now);
        purge_dialogs_tick(&self.db, self.clock.as_ref()).await.ok()
    }

    async fn data_step(&mut self, now: DateTime<Utc>) -> (Option<u64>, Option<u64>) {
        let interval = TimeDelta::from_std(DATA_PURGE_INTERVAL).unwrap_or(TimeDelta::MAX);
        if !is_interval_due(now, self.state.last_data_purge, interval) {
            return (None, None);
        }
        self.state.last_data_purge = Some(now);
        let chats = purge_removed_chats(&self.db, now, self.settings.retention.removed_chat_days)
            .await
            .map_err(|error| {
                tracing::warn!(
                    event = "removed_chats_purge_failed",
                    error_code = error.context(),
                    "removed chats purge failed"
                );
            })
            .ok();
        let journal = purge_old_change_log(&self.db, now)
            .await
            .map_err(|error| {
                tracing::warn!(
                    event = "change_log_purge_failed",
                    error_code = error.context(),
                    "journal purge failed"
                );
            })
            .ok();
        (chats, journal)
    }

    async fn backup_step(&mut self) -> BackupTick {
        let Some(handle) = &self.backup else {
            return BackupTick::Disabled;
        };
        let now = self.clock.now_utc();
        let last_backup_at = match self.db.session().await {
            Ok(mut conn) => conn.get_meta_time(MetaKey::LastBackupAt).await,
            Err(error) => Err(error),
        };
        let last_backup_at = match last_backup_at {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(
                    event = "daily_backup_check_failed",
                    error_code = error.context(),
                    "last backup time could not be read"
                );
                return BackupTick::Skipped;
            }
        };
        let last_failure = self.state.last_backup_failure.map(|(at, _)| at);
        if !backup::is_daily_backup_due(
            now,
            last_backup_at,
            last_failure,
            self.settings.daily_backup_at_utc,
        ) {
            return BackupTick::NotDue;
        }
        match handle.snapshot(BackupReason::Daily).await {
            Ok(_) => {
                self.state.last_backup_failure = None;
                BackupTick::Done
            }
            Err(error) => {
                // The owner logs `backup_failed` itself; only a lost owner needs a record.
                if matches!(error, BackupError::OwnerStopped) {
                    tracing::error!(
                        event = "backup_failed",
                        reason = BackupReason::Daily.as_str(),
                        error_code = error.code(),
                        "daily snapshot request failed"
                    );
                }
                let code = error.code();
                self.state.last_backup_failure = Some((self.clock.now_utc(), code));
                BackupTick::Failed(code)
            }
        }
    }

    async fn alert_step(&mut self) -> usize {
        if self.settings.maintainers.is_empty() {
            return 0;
        }
        let now = self.clock.now_utc();
        if !is_interval_due(now, self.state.last_alert_check, ALERT_CHECK_INTERVAL) {
            return 0;
        }
        // Also kept in `meta`, so a crash loop does not alert on every start.
        let last_alert = self.state.last_alert.max(self.stored_last_alert().await);
        if !is_alert_due(now, last_alert) {
            return 0;
        }
        self.state.last_alert_check = Some(now);
        let local_failure = self
            .state
            .last_backup_failure
            .filter(|(at, _)| now.signed_duration_since(*at) < ALERT_INTERVAL)
            .map(|(_, code)| code);
        let degradation =
            match collect_degradation(&self.db, now, self.settings.started_at, local_failure).await
            {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(
                        event = "alert_check_failed",
                        error_code = error.context(),
                        "degradation check failed"
                    );
                    return 0;
                }
            };
        let Some(alert) = Alert::from_degradation(degradation) else {
            return 0;
        };
        // Throttle on the attempt, so a Telegram outage does not mean a send on
        // every tick.
        self.state.last_alert = Some(now);
        self.store_last_alert(now).await;
        self.send_alert(&alert).await
    }

    /// `meta.last_alert_at`; `None` when unreadable (the in-memory throttle
    /// still applies).
    async fn stored_last_alert(&self) -> Option<DateTime<Utc>> {
        let stored = match self.db.session().await {
            Ok(mut conn) => conn.get_meta_time(MetaKey::LastAlertAt).await,
            Err(error) => Err(error),
        };
        stored.unwrap_or_else(|error| {
            tracing::warn!(
                event = "alert_state_read_failed",
                error_code = error.context(),
                "last alert time could not be read"
            );
            None
        })
    }

    /// Writes `meta.last_alert_at`; a failure is only logged.
    async fn store_last_alert(&self, at: DateTime<Utc>) {
        let result = async {
            let mut tx = self.db.begin().await?;
            tx.set_meta_time(MetaKey::LastAlertAt, at).await?;
            Transaction::commit(tx).await?;
            Ok::<(), StorageError>(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(
                event = "alert_state_write_failed",
                error_code = error.context(),
                "last alert time could not be stored"
            );
        }
    }

    async fn send_alert(&self, alert: &Alert) -> usize {
        let text = Html::text(&alert.to_string());
        let mut reached = 0usize;
        for &user in &self.settings.maintainers {
            let chat = match i64::try_from(user) {
                Ok(id) => ChatId(id),
                Err(error) => {
                    tracing::warn!(
                        event = "maintainer_alert_failed",
                        user_id = user,
                        "maintainer id is not a valid chat id: {error}"
                    );
                    continue;
                }
            };
            match self
                .telegram
                .send_text(chat, &text, SendOptions::new())
                .await
            {
                Ok(_) => reached += 1,
                Err(error) => tracing::warn!(
                    event = "maintainer_alert_failed",
                    user_id = user,
                    error_code = error.code(),
                    "maintainer alert not delivered"
                ),
            }
        }
        let degradation = alert.degradation();
        tracing::warn!(
            event = "maintainer_alert",
            count = reached,
            failed = degradation.failed,
            late = degradation.late,
            backup_problems = degradation.backup.len(),
            "degradation alert sent to maintainers"
        );
        reached
    }
}

#[cfg(test)]
mod tests {
    use teloxide::types::UserId;

    use super::*;
    use crate::clock::FakeClock;
    use crate::config::{BackupConfig, RateLimitConfig};
    use crate::dialog::{self, Dialog, DialogKey, DialogTtl, Lookup};
    use crate::storage::change_log::ChangeAction;
    use crate::storage::chats::{ChatDefaults, ChatKind, ChatStatus};
    use crate::storage::sqlite::OpenMode;
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::test_util::{db, now};
    use crate::storage::unix_ts;
    use crate::telegram::fake::Method;
    use crate::telegram::{ApiError, FakeTelegram};

    const CHAT: i64 = -100_300;
    const MAINTAINER: u64 = 4242;

    async fn setup() -> SqliteStorage {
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
        tx.set_chat_notifications_enabled(CHAT, false, now())
            .await
            .unwrap();
        tx.commit().await.unwrap();
        db
    }

    async fn start_at(db: &SqliteStorage, user: i64, at: DateTime<Utc>) {
        let mut tx = db.begin().await.unwrap();
        dialog::start(
            &mut tx,
            DialogKey::user(CHAT, user),
            Dialog::SettingsTz,
            DialogTtl::default(),
            at,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    fn days(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    fn secs(n: i64) -> TimeDelta {
        TimeDelta::seconds(n)
    }

    // --- dialogs ---

    #[tokio::test]
    async fn purge_removes_only_expired_dialogs() {
        let db = setup().await;
        start_at(&db, 1, now() - TimeDelta::minutes(11)).await;
        start_at(&db, 2, now() - TimeDelta::minutes(10)).await;
        start_at(&db, 3, now() - TimeDelta::minutes(9)).await;
        assert_eq!(purge_expired_dialogs(&db, now()).await.unwrap(), 2);
        let mut conn = db.session().await.unwrap();
        for (user, live) in [(1, false), (2, false), (3, true)] {
            let lookup = dialog::load(&mut conn, DialogKey::user(CHAT, user), now())
                .await
                .unwrap();
            assert_eq!(matches!(lookup, Lookup::Active(_)), live, "user {user}");
            if !live {
                assert_eq!(lookup, Lookup::None);
            }
        }
        drop(conn);
        assert_eq!(purge_expired_dialogs(&db, now()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn purge_does_not_touch_chat_settings() {
        let db = setup().await;
        start_at(&db, 1, now() - TimeDelta::hours(1)).await;
        assert_eq!(purge_expired_dialogs(&db, now()).await.unwrap(), 1);
        let mut conn = db.session().await.unwrap();
        let chat = conn.get_chat(CHAT).await.unwrap().unwrap();
        assert_eq!(chat.notifications_enabled, Some(false));
    }

    #[tokio::test]
    async fn purge_tick_uses_clock_time() {
        let db = setup().await;
        start_at(&db, 1, now()).await;
        let clock = FakeClock::new(now());
        assert_eq!(purge_dialogs_tick(&db, &clock).await.unwrap(), 0);
        clock.advance(Duration::from_secs(600));
        assert_eq!(purge_dialogs_tick(&db, &clock).await.unwrap(), 1);
    }

    #[test]
    fn purge_interval_is_ten_minutes() {
        assert_eq!(DIALOG_PURGE_INTERVAL, Duration::from_secs(600));
    }

    // --- removed chats ---

    /// Fills every table that refers to `chat` with one row.
    async fn fill_chat(db: &SqliteStorage, chat: i64, at: DateTime<Utc>) {
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(chat, ChatKind::Group, None, &ChatDefaults::default(), at)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let ts = unix_ts(at);
        let birthday_id: i64 = sqlx::query_scalar(
            "INSERT INTO birthdays (chat_id, name, name_key, day, month, source, date_set_at, \
             created_at, updated_at) \
             VALUES (?, 'Synthetic', 'synthetic', 1, 1, 'legacy', 0, ?, ?) RETURNING id",
        )
        .bind(chat)
        .bind(ts)
        .bind(ts)
        .fetch_one(db.pool())
        .await
        .unwrap();
        let delivery_id: i64 = sqlx::query_scalar(
            "INSERT INTO deliveries (chat_id, slot_date, due_at, status, created_at, updated_at) \
             VALUES (?, '2026-01-01', ?, 'failed', ?, ?) RETURNING id",
        )
        .bind(chat)
        .bind(ts)
        .bind(ts)
        .bind(ts)
        .fetch_one(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO delivery_items (delivery_id, chat_id, birthday_id, occurrence_date, \
             days_before) VALUES (?, ?, ?, '2026-01-01', 0)",
        )
        .bind(delivery_id)
        .bind(chat)
        .bind(birthday_id)
        .execute(db.pool())
        .await
        .unwrap();
        let mut tx = db.begin().await.unwrap();
        tx.record_change(chat, Some(1), ChangeAction::Add, Some(birthday_id), at)
            .await
            .unwrap();
        dialog::start(
            &mut tx,
            DialogKey::user(chat, 1),
            Dialog::SettingsTz,
            DialogTtl::default(),
            at,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }

    async fn set_status(db: &SqliteStorage, chat: i64, status: ChatStatus, at: DateTime<Utc>) {
        let mut tx = db.begin().await.unwrap();
        tx.set_chat_status(chat, status, Some("kicked"), None, at)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    /// Rows referring to `chat` in every table with a chat id.
    async fn rows_of(db: &SqliteStorage, chat: i64) -> Vec<(&'static str, i64)> {
        let mut out = Vec::new();
        for table in [
            "chats",
            "notify_offsets",
            "birthdays",
            "dialogs",
            "deliveries",
            "delivery_items",
            "change_log",
        ] {
            let n: i64 =
                sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table} WHERE chat_id = ?"))
                    .bind(chat)
                    .fetch_one(db.pool())
                    .await
                    .unwrap();
            out.push((table, n));
        }
        out
    }

    async fn chat_exists(db: &SqliteStorage, chat: i64) -> bool {
        let mut conn = db.session().await.unwrap();
        conn.get_chat(chat).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn removed_chat_is_deleted_on_day_31_with_all_rows() {
        let db = db().await;
        let removed_at = now();
        fill_chat(&db, CHAT, removed_at - TimeDelta::days(100)).await;
        set_status(&db, CHAT, ChatStatus::BotRemoved, removed_at).await;
        assert!(rows_of(&db, CHAT).await.iter().all(|(_, n)| *n >= 1));

        let clock = FakeClock::new(removed_at);
        for _ in 0..30 {
            clock.advance(Duration::from_secs(86_400));
            let at = clock.now_utc();
            if at - removed_at <= TimeDelta::days(30) {
                assert_eq!(purge_removed_chats(&db, at, days(30)).await.unwrap(), 0);
            }
        }
        assert!(chat_exists(&db, CHAT).await, "kept through day 30");
        clock.advance(Duration::from_secs(86_400));
        assert_eq!(
            purge_removed_chats(&db, clock.now_utc(), days(30))
                .await
                .unwrap(),
            1
        );
        for (table, n) in rows_of(&db, CHAT).await {
            assert_eq!(n, 0, "{table}");
        }
    }

    #[tokio::test]
    async fn retention_boundary_n_minus_and_plus_one() {
        let db = db().await;
        fill_chat(&db, CHAT, now() - TimeDelta::days(60)).await;
        set_status(&db, CHAT, ChatStatus::BotRemoved, now()).await;
        let n = days(30);
        let day = TimeDelta::days(1);
        // N−1 and exactly N days: kept.
        assert_eq!(
            purge_removed_chats(&db, now() + day * 29, n).await.unwrap(),
            0
        );
        assert_eq!(
            purge_removed_chats(&db, now() + day * 30, n).await.unwrap(),
            0
        );
        assert!(chat_exists(&db, CHAT).await);
        // One second past N days: removed.
        assert_eq!(
            purge_removed_chats(&db, now() + day * 30 + secs(1), n)
                .await
                .unwrap(),
            1
        );
        assert!(!chat_exists(&db, CHAT).await);
    }

    #[tokio::test]
    async fn retention_n_plus_one_removes() {
        let db = db().await;
        fill_chat(&db, CHAT, now() - TimeDelta::days(60)).await;
        set_status(&db, CHAT, ChatStatus::BotRemoved, now()).await;
        assert_eq!(
            purge_removed_chats(&db, now() + TimeDelta::days(31), days(30))
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn term_comes_from_config_and_defaults_to_30() {
        assert_eq!(RetentionConfig::default().removed_chat_days.get(), 30);
        let db = db().await;
        fill_chat(&db, CHAT, now() - TimeDelta::days(60)).await;
        set_status(&db, CHAT, ChatStatus::BotRemoved, now()).await;
        let at = now() + TimeDelta::days(8);
        assert_eq!(purge_removed_chats(&db, at, days(30)).await.unwrap(), 0);
        assert_eq!(purge_removed_chats(&db, at, days(7)).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn active_and_readded_chats_are_never_removed() {
        let db = db().await;
        let active = -500;
        let readded = -501;
        fill_chat(&db, active, now() - TimeDelta::days(400)).await;
        fill_chat(&db, readded, now() - TimeDelta::days(400)).await;
        set_status(
            &db,
            readded,
            ChatStatus::BotRemoved,
            now() - TimeDelta::days(300),
        )
        .await;
        set_status(
            &db,
            readded,
            ChatStatus::Active,
            now() - TimeDelta::days(200),
        )
        .await;
        assert_eq!(purge_removed_chats(&db, now(), days(30)).await.unwrap(), 0);
        assert!(chat_exists(&db, active).await);
        assert!(chat_exists(&db, readded).await);
        assert!(rows_of(&db, readded).await.iter().all(|(_, n)| *n >= 1));
    }

    #[tokio::test]
    async fn removal_of_one_chat_keeps_other_chats() {
        let db = db().await;
        let gone = -600;
        let kept = -601;
        fill_chat(&db, gone, now() - TimeDelta::days(90)).await;
        fill_chat(&db, kept, now() - TimeDelta::days(90)).await;
        set_status(
            &db,
            gone,
            ChatStatus::BotRemoved,
            now() - TimeDelta::days(31),
        )
        .await;
        assert_eq!(purge_removed_chats(&db, now(), days(30)).await.unwrap(), 1);
        assert!(rows_of(&db, kept).await.iter().all(|(_, n)| *n >= 1));
    }

    #[tokio::test]
    async fn migrated_tombstone_follows_the_same_term() {
        let db = db().await;
        let old = -700;
        let new = -1_000_000_000_700;
        fill_chat(&db, old, now() - TimeDelta::days(90)).await;
        let mut tx = db.begin().await.unwrap();
        tx.migrate_chat(old, new, now() - TimeDelta::days(40))
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(purge_removed_chats(&db, now(), days(30)).await.unwrap(), 1);
        assert!(!chat_exists(&db, old).await);
        // The data moved to the new chat stays.
        assert!(chat_exists(&db, new).await);
        let left = rows_of(&db, new).await;
        assert!(
            left.iter()
                .filter(|(t, _)| *t == "birthdays" || *t == "change_log")
                .all(|(_, n)| *n == 1),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn removed_chat_without_status_time_uses_updated_at() {
        let db = db().await;
        fill_chat(&db, CHAT, now() - TimeDelta::days(90)).await;
        sqlx::query(
            "UPDATE chats SET status = 'bot_removed', status_changed_at = NULL, updated_at = ? \
             WHERE chat_id = ?",
        )
        .bind(unix_ts(now() - TimeDelta::days(31)))
        .bind(CHAT)
        .execute(db.pool())
        .await
        .unwrap();
        assert_eq!(purge_removed_chats(&db, now(), days(30)).await.unwrap(), 1);
    }

    // --- change_log ---

    async fn journal_at(db: &SqliteStorage, at: DateTime<Utc>) {
        let mut tx = db.begin().await.unwrap();
        tx.record_change(CHAT, None, ChangeAction::Settings, None, at)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn journal_row_removed_on_day_91_kept_on_day_89() {
        let db = setup().await;
        let written = now();
        journal_at(&db, written).await;
        let clock = FakeClock::new(written);
        clock.advance(Duration::from_secs(89 * 86_400));
        assert_eq!(purge_old_change_log(&db, clock.now_utc()).await.unwrap(), 0);
        clock.advance(Duration::from_secs(2 * 86_400));
        assert_eq!(purge_old_change_log(&db, clock.now_utc()).await.unwrap(), 1);
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.list_changes_for_chat(CHAT, 100).await.unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn journal_purge_keeps_chat_and_fresh_rows() {
        let db = setup().await;
        journal_at(&db, now() - TimeDelta::days(91)).await;
        journal_at(&db, now() - TimeDelta::days(1)).await;
        assert_eq!(purge_old_change_log(&db, now()).await.unwrap(), 1);
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.list_changes_for_chat(CHAT, 100).await.unwrap().len(),
            1
        );
        assert!(conn.get_chat(CHAT).await.unwrap().is_some());
    }

    // --- alerts ---

    #[test]
    fn alert_at_most_once_per_hour() {
        assert!(is_alert_due(now(), None));
        assert!(!is_alert_due(now(), Some(now() - TimeDelta::minutes(59))));
        assert!(is_alert_due(now(), Some(now() - TimeDelta::minutes(60))));
        // The clock went back: alerts are not silenced.
        assert!(is_alert_due(now(), Some(now() + TimeDelta::minutes(5))));
    }

    #[test]
    fn lag_alert_only_above_slo_share() {
        let base = Degradation {
            sent: 200,
            late: 2,
            ..Degradation::default()
        };
        assert!(!base.is_lag_above_slo(), "exactly 1 % is within SLO");
        assert!(!base.is_degraded());
        let over = Degradation { late: 3, ..base };
        assert!(over.is_lag_above_slo());
        assert!(Alert::from_degradation(over).is_some());
        assert!(Alert::from_degradation(Degradation::default()).is_none());
    }

    #[test]
    fn alert_text_has_only_numbers_and_codes() {
        let alert = Alert::from_degradation(Degradation {
            failed: 3,
            failed_chat_gone: 1,
            sent: 10,
            late: 2,
            backup: vec![
                BackupProblem::Failed {
                    code: "vacuum".to_owned(),
                },
                BackupProblem::Stale { age_hours: 30 },
            ],
        })
        .unwrap();
        let text = alert.to_string();
        assert_eq!(
            text,
            "Birthday Bot: degradation (last 60 min)\n\
             failed deliveries: 3 (chat gone 1)\n\
             delivery lag: 2 of 10 over 120s\n\
             backup failed: vacuum\n\
             last backup 30h ago\n\
             details: /status"
        );
    }

    #[test]
    fn backup_code_from_db_is_sanitized() {
        assert_eq!(sanitize_code("vacuum_into"), "vacuum_into");
        assert_eq!(sanitize_code("<b>Иван</b> x"), "bbx");
        assert_eq!(sanitize_code("Иван"), "unknown");
        assert_eq!(sanitize_code(&"a".repeat(100)).len(), MAX_CODE_LEN);
    }

    async fn insert_delivery(
        db: &SqliteStorage,
        status: &str,
        due: DateTime<Utc>,
        sent: Option<DateTime<Utc>>,
        updated: DateTime<Utc>,
        last_error: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO deliveries (chat_id, slot_date, due_at, sent_at, status, last_error, \
             created_at, updated_at) VALUES (?, '2026-03-14', ?, ?, ?, ?, ?, ?)",
        )
        .bind(CHAT)
        .bind(unix_ts(due))
        .bind(sent.map(unix_ts))
        .bind(status)
        .bind(last_error)
        .bind(unix_ts(due))
        .bind(unix_ts(updated))
        .execute(db.pool())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn degradation_counts_window_and_excludes_catch_up() {
        let db = setup().await;
        let started = now() - TimeDelta::hours(5);
        let m = TimeDelta::minutes;
        // In window: failed (one chat gone), sent on time, sent late.
        insert_delivery(
            &db,
            "failed",
            now() - m(30),
            None,
            now() - m(10),
            Some("permanent"),
        )
        .await;
        insert_delivery(
            &db,
            "failed",
            now() - m(30),
            None,
            now() - m(5),
            Some("chat_gone"),
        )
        .await;
        insert_delivery(
            &db,
            "sent",
            now() - m(20),
            Some(now() - m(19)),
            now() - m(19),
            None,
        )
        .await;
        insert_delivery(
            &db,
            "sent",
            now() - m(20),
            Some(now() - m(10)),
            now() - m(10),
            None,
        )
        .await;
        // Catch-up after downtime: due before start, late, but outside SLO.
        insert_delivery(
            &db,
            "sent",
            started - m(60),
            Some(now() - m(1)),
            now() - m(1),
            None,
        )
        .await;
        // Outside the window.
        insert_delivery(&db, "failed", now() - m(200), None, now() - m(61), None).await;

        let degradation = collect_degradation(&db, now(), started, None)
            .await
            .unwrap();
        assert_eq!(degradation.failed, 2);
        assert_eq!(degradation.failed_chat_gone, 1);
        assert_eq!(degradation.sent, 2);
        assert_eq!(degradation.late, 1);
        assert!(degradation.backup.is_empty());
        assert!(degradation.is_degraded());
    }

    #[tokio::test]
    async fn backup_failure_and_stale_backup_are_degradation() {
        let db = setup().await;
        let mut tx = db.begin().await.unwrap();
        tx.set_meta_time(MetaKey::LastBackupAt, now() - TimeDelta::hours(27))
            .await
            .unwrap();
        tx.set_meta(MetaKey::LastBackupError, "vacuum")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let degradation = collect_degradation(&db, now(), now(), None).await.unwrap();
        assert_eq!(
            degradation.backup,
            vec![
                BackupProblem::Failed {
                    code: "vacuum".to_owned()
                },
                BackupProblem::Stale { age_hours: 27 }
            ]
        );

        // Healthy backup 25 h ago, no error; a local failure is reported.
        let mut tx = db.begin().await.unwrap();
        tx.set_meta_time(MetaKey::LastBackupAt, now() - TimeDelta::hours(25))
            .await
            .unwrap();
        tx.delete_meta(MetaKey::LastBackupError).await.unwrap();
        tx.commit().await.unwrap();
        let degradation = collect_degradation(&db, now(), now(), None).await.unwrap();
        assert!(degradation.backup.is_empty());
        let degradation = collect_degradation(&db, now(), now(), Some("owner_stopped"))
            .await
            .unwrap();
        assert_eq!(
            degradation.backup,
            vec![BackupProblem::Failed {
                code: "owner_stopped".to_owned()
            }]
        );
    }

    // --- maintenance task ---

    struct Env {
        _dir: tempfile::TempDir,
        db: SqliteStorage,
        clock: FakeClock,
        telegram: Arc<FakeTelegram>,
        backup_dir: std::path::PathBuf,
    }

    async fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let db = SqliteStorage::open(&dir.path().join("bot.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let backup_dir = dir.path().join("backups");
        Env {
            _dir: dir,
            db,
            clock: FakeClock::new(now()),
            telegram: FakeTelegram::shared(),
            backup_dir,
        }
    }

    fn settings(maintainers: Vec<u64>) -> MaintenanceSettings {
        MaintenanceSettings {
            retention: RetentionConfig::default(),
            daily_backup_at_utc: TimeOfDay::new(3, 30).unwrap(),
            maintainers,
            started_at: now(),
            tick: Duration::from_secs(60),
        }
    }

    fn maintenance(env: &Env, backup: bool, maintainers: Vec<u64>) -> Maintenance<SqliteStorage> {
        let handle = backup.then(|| {
            let config = BackupConfig {
                dir: env.backup_dir.clone(),
                ..BackupConfig::default()
            };
            backup::spawn_owner(env.db.clone(), config, env.clock.shared()).0
        });
        Maintenance::new(
            env.db.clone(),
            env.clock.shared(),
            env.telegram.clone(),
            handle,
            settings(maintainers),
        )
    }

    fn snapshots(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| {
                        backup::parse_snapshot_name(&e.file_name().to_string_lossy()).is_some()
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    async fn last_backup_at(db: &SqliteStorage) -> Option<DateTime<Utc>> {
        let mut conn = db.session().await.unwrap();
        conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap()
    }

    #[tokio::test]
    async fn first_tick_takes_daily_snapshot_then_waits_for_slot() {
        let env = env().await;
        let mut task = maintenance(&env, true, vec![]);
        // 12:00 with no snapshot at all: first tick after start makes one.
        let report = task.tick().await;
        assert_eq!(report.backup, BackupTick::Done);
        assert_eq!(snapshots(&env.backup_dir), 1);
        assert_eq!(last_backup_at(&env.db).await, Some(now()));
        // Later the same day: not due.
        env.clock.advance(Duration::from_secs(3600));
        assert_eq!(task.tick().await.backup, BackupTick::NotDue);
        // Next day past 03:30 UTC: due again.
        env.clock.advance(Duration::from_secs(16 * 3600));
        assert_eq!(task.tick().await.backup, BackupTick::Done);
        assert_eq!(snapshots(&env.backup_dir), 2);
    }

    #[tokio::test]
    async fn restart_after_daily_slot_backs_up_on_first_tick() {
        let env = env().await;
        // Last snapshot yesterday 03:30; the process restarts today at 12:00
        // (the 03:30 slot was missed during downtime).
        let mut tx = env.db.begin().await.unwrap();
        tx.set_meta_time(
            MetaKey::LastBackupAt,
            now() - TimeDelta::hours(32) - TimeDelta::minutes(30),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut task = maintenance(&env, true, vec![]);
        assert_eq!(task.tick().await.backup, BackupTick::Done);
    }

    #[tokio::test]
    async fn failed_backup_retried_after_10_min_and_alerted_once_per_hour() {
        let env = env().await;
        // A regular file where the backup directory should be: every
        // snapshot fails.
        std::fs::write(&env.backup_dir, b"not a dir").unwrap();
        let mut task = maintenance(&env, true, vec![MAINTAINER]);

        let report = task.tick().await;
        assert!(matches!(report.backup, BackupTick::Failed(_)));
        assert_eq!(report.alerts_sent, 1);
        let sent = env.telegram.sent_to(ChatId(4242));
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text.contains("backup failed:"), "{}", sent[0].text);

        // 5 min later: no new attempt, no new alert.
        env.clock.advance(Duration::from_secs(300));
        let report = task.tick().await;
        assert_eq!(report.backup, BackupTick::NotDue);
        assert_eq!(report.alerts_sent, 0);

        // 10 min after the failure: retried (fails again), alert throttled.
        env.clock.advance(Duration::from_secs(300));
        let report = task.tick().await;
        assert!(matches!(report.backup, BackupTick::Failed(_)));
        assert_eq!(report.alerts_sent, 0);

        // One hour after the first alert: alerted again.
        env.clock.advance(Duration::from_secs(50 * 60));
        assert_eq!(task.tick().await.alerts_sent, 1);
        assert_eq!(env.telegram.sent_to(ChatId(4242)).len(), 2);
    }

    #[tokio::test]
    async fn failed_delivery_alerts_maintainers_without_pii() {
        let env = env().await;
        let mut tx = env.db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        insert_delivery(
            &env.db,
            "failed",
            now() - TimeDelta::minutes(3),
            None,
            now() - TimeDelta::minutes(1),
            Some("permanent"),
        )
        .await;
        let mut task = maintenance(&env, false, vec![MAINTAINER, 4343]);
        let report = task.tick().await;
        assert_eq!(report.backup, BackupTick::Disabled);
        assert_eq!(report.alerts_sent, 2);
        let text = &env.telegram.sent_to(ChatId(4343))[0].text;
        assert!(text.contains("failed deliveries: 1"), "{text}");
        assert!(!text.contains(&CHAT.to_string()), "{text}");
        assert!(!text.contains("100300"), "{text}");

        // A second failure 10 minutes later waits for the hourly window.
        insert_delivery(
            &env.db,
            "failed",
            now(),
            None,
            now() + TimeDelta::minutes(10),
            Some("permanent"),
        )
        .await;
        env.clock.advance(Duration::from_secs(600));
        assert_eq!(task.tick().await.alerts_sent, 0);
        env.clock.advance(Duration::from_secs(50 * 60));
        assert_eq!(task.tick().await.alerts_sent, 2);
    }

    #[tokio::test]
    async fn no_alert_when_healthy_or_without_maintainers() {
        let env = env().await;
        let mut task = maintenance(&env, true, vec![MAINTAINER]);
        let report = task.tick().await;
        assert_eq!(report.backup, BackupTick::Done);
        assert_eq!(report.alerts_sent, 0);
        assert!(env.telegram.sent().is_empty());

        std::fs::remove_dir_all(&env.backup_dir).unwrap();
        std::fs::write(&env.backup_dir, b"x").unwrap();
        env.clock.advance(Duration::from_secs(25 * 3600));
        let mut silent = maintenance(&env, true, vec![]);
        let report = silent.tick().await;
        assert!(matches!(report.backup, BackupTick::Failed(_)));
        assert_eq!(report.alerts_sent, 0);
        assert!(env.telegram.sent().is_empty());
    }

    #[tokio::test]
    async fn alert_send_failure_is_throttled_too() {
        let env = env().await;
        std::fs::write(&env.backup_dir, b"x").unwrap();
        env.telegram
            .fail_always(Method::SendText, None, ApiError::transient("network"));
        let mut task = maintenance(&env, true, vec![MAINTAINER]);
        assert_eq!(task.tick().await.alerts_sent, 0);
        let attempts = env.telegram.call_count(Method::SendText);
        assert_eq!(attempts, 1);
        env.clock.advance(Duration::from_secs(600));
        task.tick().await;
        assert_eq!(env.telegram.call_count(Method::SendText), attempts);
    }

    #[tokio::test]
    async fn alert_throttle_survives_restart() {
        let env = env().await;
        std::fs::write(&env.backup_dir, b"x").unwrap();
        let mut first = maintenance(&env, true, vec![MAINTAINER]);
        assert_eq!(first.tick().await.alerts_sent, 1);
        assert_eq!(env.telegram.call_count(Method::SendText), 1);
        drop(first);
        // A restart one minute later with the same degradation: silent.
        env.clock.advance(Duration::from_secs(60));
        let mut second = maintenance(&env, true, vec![MAINTAINER]);
        assert_eq!(second.tick().await.alerts_sent, 0);
        assert_eq!(env.telegram.call_count(Method::SendText), 1);
        drop(second);
        // 61 minutes after the first alert: a new instance alerts again.
        env.clock.advance(Duration::from_secs(60 * 60));
        let mut third = maintenance(&env, true, vec![MAINTAINER]);
        assert_eq!(third.tick().await.alerts_sent, 1);
        assert_eq!(env.telegram.call_count(Method::SendText), 2);
    }

    #[tokio::test]
    async fn huge_retention_term_does_not_panic_and_removes_nothing() {
        let max = NonZeroU32::MAX;
        assert_eq!(removed_chat_cutoff(now(), max), DateTime::<Utc>::MIN_UTC);
        let db = db().await;
        fill_chat(&db, CHAT, now() - TimeDelta::days(400)).await;
        set_status(
            &db,
            CHAT,
            ChatStatus::BotRemoved,
            now() - TimeDelta::days(300),
        )
        .await;
        assert_eq!(purge_removed_chats(&db, now(), max).await.unwrap(), 0);
        assert!(chat_exists(&db, CHAT).await);
    }

    #[tokio::test]
    async fn tick_prunes_idle_rate_limit_keys() {
        let env = env().await;
        let limiter = Arc::new(RateLimiter::new(
            &RateLimitConfig::default(),
            env.clock.shared(),
        ));
        let mut task = maintenance(&env, false, vec![]).with_rate_limit(limiter.clone());
        for user in 1..=50_u64 {
            assert!(matches!(
                limiter.check_user(ChatId(-100), Some(UserId(user))),
                crate::rate_limit::Decision::Allowed
            ));
        }
        // Still within the quota period: every key is kept.
        let report = task.tick().await;
        assert_eq!(report.rate_limit_keys, Some(50));
        assert_eq!(limiter.tracked_keys(), 50);
        // Once every budget is full again the keys are forgotten.
        env.clock.advance(Duration::from_secs(3_600));
        let report = task.tick().await;
        assert_eq!(report.rate_limit_keys, Some(0));
        assert_eq!(limiter.tracked_keys(), 0);
    }

    #[tokio::test]
    async fn tick_without_rate_limiter_skips_pruning() {
        let env = env().await;
        let mut task = maintenance(&env, false, vec![]);
        assert_eq!(task.tick().await.rate_limit_keys, None);
    }

    #[tokio::test]
    async fn maintenance_step_panic_is_contained() {
        let caught = run_guarded("test", async { panic!("synthetic") }).await;
        let value: Option<u8> = caught;
        assert_eq!(value, None);
        assert_eq!(run_guarded("test", async { 7_u8 }).await, Some(7));
    }

    #[tokio::test]
    async fn tick_runs_retention_hourly() {
        let env = env().await;
        fill_chat(&env.db, CHAT, now() - TimeDelta::days(200)).await;
        let mut tx = env.db.begin().await.unwrap();
        tx.set_chat_status(
            CHAT,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            now() - TimeDelta::days(29) - TimeDelta::hours(23) - TimeDelta::minutes(30),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut task = maintenance(&env, false, vec![]);
        let report = task.tick().await;
        assert_eq!(report.chats_purged, Some(0));
        // fill_chat wrote a journal row 200 days ago.
        assert_eq!(report.change_log_purged, Some(1));
        assert!(report.dialogs_purged.is_some());

        // Within the hour: not repeated.
        env.clock.advance(Duration::from_secs(600));
        let report = task.tick().await;
        assert_eq!(report.chats_purged, None);
        assert_eq!(report.change_log_purged, None);
        assert!(report.dialogs_purged.is_some(), "dialogs every 10 min");

        // The next hourly pass is past day 30: the chat goes.
        env.clock.advance(Duration::from_secs(3000));
        assert_eq!(task.tick().await.chats_purged, Some(1));
        assert!(!chat_exists(&env.db, CHAT).await);
    }

    #[tokio::test]
    async fn run_stops_on_shutdown() {
        let env = env().await;
        let task = maintenance(&env, false, vec![]);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(task.run(async {
            let _ = rx.await;
        }));
        tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
    }
}
