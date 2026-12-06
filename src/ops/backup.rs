//! Online database snapshots (`VACUUM INTO`) with rotation.
//!
//! Snapshots are written to a 0600 temporary file, synced and renamed, so a
//! half-written copy is never visible or readable by others. One owner task
//! per process ([`spawn_owner`]) serializes all snapshots and records each
//! outcome in `meta`.

use std::fmt;
use std::fs::{self, File};
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, NaiveTime, TimeDelta, Utc};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::clock::SharedClock;
use crate::config::{BackupConfig, TimeOfDay};
use crate::storage::meta::MetaKey;
use crate::storage::{MetaRepository, Storage, StorageError, Transaction};

/// Snapshot file mode: owner only.
const SNAPSHOT_FILE_MODE: u32 = 0o600;

/// Backup directory mode: owner only.
const BACKUP_DIR_MODE: u32 = 0o700;

/// Prefix of snapshot file names.
pub const SNAPSHOT_PREFIX: &str = "bot-";

/// Extension of snapshot and temporary files.
const SNAPSHOT_EXTENSION: &str = ".sqlite";

/// Suffix that marks a snapshot taken before migrations.
const PRE_MIGRATION_SUFFIX: &str = "-pre-migrate";

/// Prefix of temporary files written by `VACUUM INTO`.
const TEMP_PREFIX: &str = ".tmp-";

/// Age after which a daily snapshot is due regardless of `daily_at_utc`.
const DAILY_INTERVAL: TimeDelta = TimeDelta::hours(24);

/// Minimum pause between a failed snapshot and the next daily attempt.
pub const RETRY_AFTER_FAILURE: TimeDelta = TimeDelta::minutes(10);

/// Age after which a leftover temporary file (a crashed snapshot) is
/// removed by rotation.
const STALE_TEMP_AGE: Duration = Duration::from_secs(60 * 60);

/// Request queue capacity of the owner task.
const REQUEST_QUEUE: usize = 8;

/// Timestamp format in file names (UTC).
const NAME_TIMESTAMP_FORMAT: &str = "%Y%m%d-%H%M%S";

/// Length of a [`NAME_TIMESTAMP_FORMAT`] timestamp.
const NAME_TIMESTAMP_LEN: usize = 15;

/// Who asked for a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BackupReason {
    /// Maintenance tick.
    Daily,
    /// `/backup` from a maintainer.
    Maintainer,
    /// CLI `birthday_bot backup`.
    Cli,
    /// Automatic snapshot before migrations.
    PreMigration,
}

impl BackupReason {
    /// Stable code for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Maintainer => "maintainer",
            Self::Cli => "cli",
            Self::PreMigration => "pre_migration",
        }
    }
}

/// Step of the snapshot protocol; names the failed step in errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BackupStep {
    /// Creating or checking the backup directory.
    PrepareDir,
    /// Creating the empty 0600 temporary file.
    CreateTemp,
    /// `VACUUM INTO` the temporary file.
    Vacuum,
    /// `fsync` of the temporary file.
    SyncFile,
    /// Setting mode 0600 on the temporary file.
    SetMode,
    /// Renaming the temporary file to the snapshot name.
    Rename,
    /// `fsync` of the backup directory.
    SyncDir,
    /// Listing and deleting old snapshots.
    Rotate,
}

impl BackupStep {
    /// Stable name of the step.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrepareDir => "prepare_dir",
            Self::CreateTemp => "create_temp",
            Self::Vacuum => "vacuum",
            Self::SyncFile => "sync_file",
            Self::SetMode => "set_mode",
            Self::Rename => "rename",
            Self::SyncDir => "sync_dir",
            Self::Rotate => "rotate",
        }
    }

    const fn error_code(self) -> &'static str {
        match self {
            Self::PrepareDir => "backup.prepare_dir",
            Self::CreateTemp => "backup.create_temp",
            Self::Vacuum => "backup.vacuum",
            Self::SyncFile => "backup.sync_file",
            Self::SetMode => "backup.set_mode",
            Self::Rename => "backup.rename",
            Self::SyncDir => "backup.sync_dir",
            Self::Rotate => "backup.rotate",
        }
    }
}

/// Snapshot error; `Display` never holds file contents or SQL error text.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BackupError {
    /// A file system step failed.
    #[error("backup step {} failed: {source}", step.as_str())]
    Io {
        /// Failed step.
        step: BackupStep,
        /// I/O error.
        #[source]
        source: io::Error,
    },
    /// The online copy failed (disk full, I/O error, locked database, …).
    #[error("VACUUM INTO failed")]
    Vacuum(#[source] StorageError),
    /// Backup directory path is not valid UTF-8, so SQLite cannot take it.
    #[error("backup directory path is not valid UTF-8")]
    NonUtf8Path,
    /// Owner task is not running.
    #[error("backup task is not running")]
    OwnerStopped,
}

impl BackupError {
    /// Stable code for `meta.last_backup_error` and the `error_code` field.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { step, .. } => step.error_code(),
            Self::Vacuum(_) => "backup.vacuum_sql",
            Self::NonUtf8Path => "backup.non_utf8_path",
            Self::OwnerStopped => "backup.owner_stopped",
        }
    }

    fn io(step: BackupStep) -> impl FnOnce(io::Error) -> Self {
        move |source| Self::Io { step, source }
    }
}

/// Successfully written snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Snapshot file path.
    pub path: PathBuf,
    /// Time of the snapshot (injected clock).
    pub taken_at: DateTime<Utc>,
    /// File size in bytes.
    pub bytes: u64,
    /// Old snapshots removed by rotation.
    pub removed: usize,
}

impl Snapshot {
    /// File name; a timestamp only, no personal data.
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// Snapshot file name, e.g. `bot-20260314-120000.sqlite`.
fn snapshot_file_name(taken_at: DateTime<Utc>, reason: BackupReason) -> String {
    let suffix = match reason {
        BackupReason::PreMigration => PRE_MIGRATION_SUFFIX,
        BackupReason::Daily | BackupReason::Maintainer | BackupReason::Cli => "",
    };
    format!(
        "{SNAPSHOT_PREFIX}{}{suffix}{SNAPSHOT_EXTENSION}",
        taken_at.format(NAME_TIMESTAMP_FORMAT)
    )
}

/// Timestamp of a snapshot file name; `None` for any other name, so rotation
/// never touches foreign files.
pub fn parse_snapshot_name(name: &str) -> Option<DateTime<Utc>> {
    let middle = name
        .strip_prefix(SNAPSHOT_PREFIX)?
        .strip_suffix(SNAPSHOT_EXTENSION)?;
    let stamp = middle.get(..NAME_TIMESTAMP_LEN)?;
    let rest = middle.get(NAME_TIMESTAMP_LEN..)?;
    if !rest.is_empty() && rest != PRE_MIGRATION_SUFFIX {
        return None;
    }
    let parsed = NaiveDateTime::parse_from_str(stamp, NAME_TIMESTAMP_FORMAT).ok()?;
    // `%Y` accepts signs and other widths: require the exact canonical form.
    if parsed.format(NAME_TIMESTAMP_FORMAT).to_string() != stamp {
        return None;
    }
    Some(parsed.and_utc())
}

fn temp_file_name(now: DateTime<Utc>) -> String {
    format!(
        "{TEMP_PREFIX}{}-{}{SNAPSHOT_EXTENSION}",
        now.format(NAME_TIMESTAMP_FORMAT),
        std::process::id()
    )
}

fn is_temp_name(name: &str) -> bool {
    name.starts_with(TEMP_PREFIX) && name.ends_with(SNAPSHOT_EXTENSION)
}

/// Indices of the snapshots rotation removes.
///
/// Keeps the `keep` newest and removes those older than `max_age_days`, but
/// never the newest one. `fresh`, the snapshot just written, is never
/// removed and counts as the newest even if the clock went back.
fn plan_rotation(
    taken_at: &[DateTime<Utc>],
    fresh: Option<usize>,
    keep: NonZeroU32,
    max_age_days: NonZeroU32,
    now: DateTime<Utc>,
) -> Vec<usize> {
    let keep = usize::try_from(keep.get()).unwrap_or(usize::MAX);
    let max_age = TimeDelta::days(i64::from(max_age_days.get()));
    let mut newest_first: Vec<(usize, DateTime<Utc>)> =
        taken_at.iter().copied().enumerate().collect();
    newest_first.sort_by(|(ia, a), (ib, b)| {
        let a_fresh = Some(*ia) == fresh;
        let b_fresh = Some(*ib) == fresh;
        b_fresh.cmp(&a_fresh).then(b.cmp(a)).then(ia.cmp(ib))
    });
    let mut remove: Vec<usize> = newest_first
        .iter()
        .enumerate()
        .filter_map(|(rank, (index, time))| {
            let beyond_keep = rank >= keep;
            let too_old = rank > 0 && now.signed_duration_since(*time) > max_age;
            (beyond_keep || too_old).then_some(*index)
        })
        .collect();
    remove.sort_unstable();
    remove
}

/// Whether the daily snapshot is due now; a missed slot is made up on the
/// next tick.
///
/// Due when there is no snapshot, the last one is 24 h old, today's
/// `daily_at_utc` has passed since it, or it lies in the future (the clock
/// went back). Not due within [`RETRY_AFTER_FAILURE`] of a failure.
pub fn is_daily_backup_due(
    now: DateTime<Utc>,
    last_backup_at: Option<DateTime<Utc>>,
    last_failure_at: Option<DateTime<Utc>>,
    daily_at_utc: TimeOfDay,
) -> bool {
    if let Some(failed) = last_failure_at {
        let since = now.signed_duration_since(failed);
        if since >= TimeDelta::zero() && since < RETRY_AFTER_FAILURE {
            return false;
        }
    }
    let Some(last) = last_backup_at else {
        return true;
    };
    if last > now || now.signed_duration_since(last) >= DAILY_INTERVAL {
        return true;
    }
    let slot = NaiveTime::from_hms_opt(
        u32::from(daily_at_utc.hour()),
        u32::from(daily_at_utc.minute()),
        0,
    )
    .map(|time| now.date_naive().and_time(time).and_utc());
    match slot {
        Some(slot) => now >= slot && last < slot,
        None => false,
    }
}

/// Takes one snapshot of `db` and rotates old ones.
///
/// Does not serialize itself: only the owner task or a CLI command without
/// a running bot may call it. A snapshot in the same second replaces the
/// existing one.
///
/// # Errors
///
/// [`BackupError`] for the failed step; the temporary file is removed.
async fn take_snapshot<S: Storage>(
    db: &S,
    settings: &BackupConfig,
    now: DateTime<Utc>,
    reason: BackupReason,
) -> Result<Snapshot, BackupError> {
    take_snapshot_with(db, settings, now, reason, |_| Ok(())).await
}

/// [`take_snapshot`] with a hook before every step for fault injection.
async fn take_snapshot_with<S: Storage, F>(
    db: &S,
    settings: &BackupConfig,
    now: DateTime<Utc>,
    reason: BackupReason,
    mut hook: F,
) -> Result<Snapshot, BackupError>
where
    F: FnMut(BackupStep) -> io::Result<()> + Send,
{
    let dir = settings.dir.as_path();
    run_step(&mut hook, BackupStep::PrepareDir, || ensure_dir(dir))?;
    let temp = dir.join(temp_file_name(now));
    let target = dir.join(snapshot_file_name(now, reason));
    let bytes = match write_snapshot(db, dir, &temp, &target, &mut hook).await {
        Ok(bytes) => bytes,
        Err(error) => {
            remove_quietly(&temp);
            return Err(error);
        }
    };
    let removed = match run_step(&mut hook, BackupStep::Rotate, || {
        rotate(
            dir,
            target.file_name(),
            settings.keep,
            settings.max_age_days,
            now,
        )
    }) {
        Ok(removed) => removed,
        Err(error) => {
            tracing::warn!(
                event = "backup_rotation_failed",
                error_code = error.code(),
                "old snapshots were not rotated"
            );
            0
        }
    };
    Ok(Snapshot {
        path: target,
        taken_at: now,
        bytes,
        removed,
    })
}

async fn write_snapshot<S: Storage, F>(
    db: &S,
    dir: &Path,
    temp: &Path,
    target: &Path,
    hook: &mut F,
) -> Result<u64, BackupError>
where
    F: FnMut(BackupStep) -> io::Result<()> + Send,
{
    // SQLite takes the target as text; reject an unrepresentable path before
    // touching the file system.
    if temp.to_str().is_none() {
        return Err(BackupError::NonUtf8Path);
    }
    run_step(hook, BackupStep::CreateTemp, || create_temp(temp))?;
    hook(BackupStep::Vacuum).map_err(BackupError::io(BackupStep::Vacuum))?;
    db.snapshot_to(temp).await.map_err(BackupError::Vacuum)?;
    let bytes = run_step(hook, BackupStep::SyncFile, || {
        let file = File::open(temp)?;
        file.sync_all()?;
        Ok(file.metadata()?.len())
    })?;
    run_step(hook, BackupStep::SetMode, || {
        set_mode(temp, SNAPSHOT_FILE_MODE)
    })?;
    run_step(hook, BackupStep::Rename, || fs::rename(temp, target))?;
    run_step(hook, BackupStep::SyncDir, || sync_dir(dir))?;
    Ok(bytes)
}

fn run_step<F, T>(
    hook: &mut F,
    step: BackupStep,
    op: impl FnOnce() -> io::Result<T>,
) -> Result<T, BackupError>
where
    F: FnMut(BackupStep) -> io::Result<()>,
{
    hook(step)
        .and_then(|()| op())
        .map_err(BackupError::io(step))
}

/// Creates the backup directory with mode 0700, or narrows an existing one
/// to 0700.
fn ensure_dir(dir: &Path) -> io::Result<()> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                if mode & 0o077 != 0 {
                    tracing::warn!(
                        event = "backup_dir_permissions_fixed",
                        mode = format_args!("{mode:o}"),
                        "backup directory permissions are too wide, setting 0700"
                    );
                    set_mode(dir, BACKUP_DIR_MODE)?;
                }
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "backup path is not a directory",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(BACKUP_DIR_MODE);
            }
            builder.create(dir)
        }
        Err(error) => Err(error),
    }
}

/// Creates an empty 0600 file, replacing a leftover one; `VACUUM INTO`
/// keeps its mode.
fn create_temp(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(SNAPSHOT_FILE_MODE);
    }
    options.open(path).map(drop)
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn remove_quietly(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(
            event = "backup_temp_cleanup_failed",
            error_kind = %error.kind(),
            "temporary snapshot file was not removed"
        ),
    }
}

/// Applies [`plan_rotation`] in `dir` and removes stale temporary files;
/// other files are never touched. Returns the number of removed snapshots.
fn rotate(
    dir: &Path,
    fresh: Option<&std::ffi::OsStr>,
    keep: NonZeroU32,
    max_age_days: NonZeroU32,
    now: DateTime<Utc>,
) -> io::Result<usize> {
    let mut snapshots: Vec<(String, DateTime<Utc>)> = Vec::new();
    let stale_before = now
        .checked_sub_signed(TimeDelta::from_std(STALE_TEMP_AGE).unwrap_or(TimeDelta::zero()))
        .unwrap_or(now);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(taken_at) = parse_snapshot_name(&name) {
            snapshots.push((name, taken_at));
        } else if is_temp_name(&name) {
            let modified: DateTime<Utc> = entry.metadata()?.modified()?.into();
            if modified < stale_before {
                remove_ignoring_missing(&dir.join(&name))?;
            }
        }
    }
    snapshots.sort_by(|(a, _), (b, _)| a.cmp(b));
    let times: Vec<DateTime<Utc>> = snapshots.iter().map(|(_, time)| *time).collect();
    let fresh = fresh.and_then(|fresh| {
        snapshots
            .iter()
            .position(|(name, _)| std::ffi::OsStr::new(name) == fresh)
    });
    let remove = plan_rotation(&times, fresh, keep, max_age_days, now);
    for index in &remove {
        if let Some((name, _)) = snapshots.get(*index) {
            remove_ignoring_missing(&dir.join(name))?;
        }
    }
    Ok(remove.len())
}

fn remove_ignoring_missing(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Records a snapshot outcome in `meta` in one transaction; a failure keeps
/// `last_backup_at`.
///
/// # Errors
///
/// [`StorageError`] if `meta` cannot be written.
async fn record_outcome<S: Storage>(
    db: &S,
    outcome: Result<&Snapshot, &BackupError>,
) -> Result<(), StorageError> {
    let mut tx = db.begin().await?;
    match outcome {
        Ok(snapshot) => {
            tx.set_meta_time(MetaKey::LastBackupAt, snapshot.taken_at)
                .await?;
            tx.delete_meta(MetaKey::LastBackupError).await?;
        }
        Err(error) => {
            tx.set_meta(MetaKey::LastBackupError, error.code()).await?;
        }
    }
    Transaction::commit(tx).await?;
    Ok(())
}

fn log_outcome(reason: BackupReason, outcome: &Result<Snapshot, BackupError>, duration: Duration) {
    let duration_ms = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Ok(snapshot) => tracing::info!(
            event = "backup_done",
            reason = reason.as_str(),
            bytes = snapshot.bytes,
            count = snapshot.removed,
            duration_ms,
            "database snapshot written"
        ),
        Err(error) => tracing::error!(
            event = "backup_failed",
            reason = reason.as_str(),
            error_code = error.code(),
            duration_ms,
            "database snapshot failed"
        ),
    }
}

/// Handle to the backup owner task; the owner stops once every handle is
/// dropped and the queue is served.
#[derive(Debug, Clone)]
pub struct BackupHandle {
    tx: mpsc::Sender<BackupRequest>,
}

impl BackupHandle {
    /// Requests a snapshot and waits for its outcome.
    ///
    /// # Errors
    ///
    /// The snapshot's [`BackupError`], or [`BackupError::OwnerStopped`].
    pub async fn snapshot(&self, reason: BackupReason) -> Result<Snapshot, BackupError> {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(BackupRequest { reason, reply })
            .await
            .map_err(|_| BackupError::OwnerStopped)?;
        response.await.map_err(|_| BackupError::OwnerStopped)?
    }
}

/// Spawns the single owner task of the backup directory.
///
/// A failure to write `meta` is only logged and does not change the reply.
pub fn spawn_owner<S: Storage>(
    db: S,
    settings: BackupConfig,
    clock: SharedClock,
) -> (BackupHandle, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel(REQUEST_QUEUE);
    let task = tokio::spawn(run_owner(db, settings, clock, rx));
    (BackupHandle { tx }, task)
}

async fn run_owner<S: Storage>(
    db: S,
    settings: BackupConfig,
    clock: SharedClock,
    mut rx: mpsc::Receiver<BackupRequest>,
) {
    while let Some(request) = rx.recv().await {
        let started = clock.now_monotonic();
        let outcome = take_snapshot(&db, &settings, clock.now_utc(), request.reason).await;
        log_outcome(
            request.reason,
            &outcome,
            clock.now_monotonic().saturating_since(started),
        );
        if let Err(error) = record_outcome(&db, outcome.as_ref()).await {
            tracing::warn!(
                event = "backup_meta_failed",
                error_code = error.context(),
                "backup outcome was not recorded in meta"
            );
        }
        // The requester may have given up; the outcome is in meta.
        let _ = request.reply.send(outcome);
    }
}

/// Request to the owner task.
#[derive(Debug)]
struct BackupRequest {
    reason: BackupReason,
    reply: oneshot::Sender<Result<Snapshot, BackupError>>,
}

/// Error of [`migrate_with_snapshot`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MigrateError {
    /// Snapshot failed; no migration was applied.
    #[error("snapshot before migration failed: {0}")]
    Snapshot(#[source] BackupError),
    /// Inspecting or applying migrations failed; a database written by a
    /// newer release is refused.
    #[error("{0}")]
    Storage(#[source] StorageError),
}

/// Result of [`migrate_with_snapshot`].
#[derive(Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    /// Versions applied, ascending.
    pub applied: Vec<i64>,
    /// Snapshot taken before the migrations, if needed.
    pub snapshot: Option<Snapshot>,
}

/// Applies pending migrations, taking a snapshot first when the database
/// has at least one table.
///
/// If the snapshot fails, nothing is migrated. Must run before the owner
/// task exists: nothing else may write snapshots then.
///
/// # Errors
///
/// [`MigrateError::Snapshot`] or [`MigrateError::Storage`].
pub async fn migrate_with_snapshot<S: Storage>(
    db: &S,
    settings: &BackupConfig,
    now: DateTime<Utc>,
) -> Result<MigrationOutcome, MigrateError> {
    let pending = db
        .pending_migrations()
        .await
        .map_err(MigrateError::Storage)?;
    let snapshot = if !pending.is_empty() && has_tables(db).await? {
        let outcome = take_snapshot(db, settings, now, BackupReason::PreMigration).await;
        log_outcome(BackupReason::PreMigration, &outcome, Duration::ZERO);
        match outcome {
            Ok(snapshot) => Some(snapshot),
            Err(error) => {
                // Best effort: `meta` may not exist before the migrations.
                if let Err(meta_error) = record_outcome(db, Err(&error)).await {
                    tracing::debug!(
                        event = "backup_meta_failed",
                        error_code = meta_error.context(),
                        "backup failure was not recorded in meta"
                    );
                }
                return Err(MigrateError::Snapshot(error));
            }
        }
    } else {
        None
    };
    db.migrate().await.map_err(MigrateError::Storage)?;
    if let Some(snapshot) = &snapshot {
        if let Err(error) = record_outcome(db, Ok(snapshot)).await {
            tracing::warn!(
                event = "backup_meta_failed",
                error_code = error.context(),
                "backup outcome was not recorded in meta"
            );
        }
    }
    if !pending.is_empty() {
        tracing::info!(
            event = "migrations_applied",
            count = pending.len(),
            "database migrations applied"
        );
    }
    Ok(MigrationOutcome {
        applied: pending,
        snapshot,
    })
}

impl fmt::Debug for MigrationOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigrationOutcome")
            .field("applied", &self.applied.len())
            .field("snapshot", &self.snapshot)
            .finish()
    }
}

async fn has_tables<S: Storage>(db: &S) -> Result<bool, MigrateError> {
    let empty = db.is_empty().await.map_err(MigrateError::Storage)?;
    Ok(!empty)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::TimeZone;
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;
    use crate::clock::FakeClock;
    use crate::storage::sqlite::OpenMode;
    use crate::storage::sqlite::SqliteStorage;

    /// Snapshot steps in protocol order, rotation excluded.
    const SNAPSHOT_STEPS: [BackupStep; 7] = [
        BackupStep::PrepareDir,
        BackupStep::CreateTemp,
        BackupStep::Vacuum,
        BackupStep::SyncFile,
        BackupStep::SetMode,
        BackupStep::Rename,
        BackupStep::SyncDir,
    ];

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 14, 12, 0, 0).unwrap()
    }

    fn non_zero(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn settings(dir: &Path) -> BackupConfig {
        BackupConfig {
            dir: dir.to_path_buf(),
            ..BackupConfig::default()
        }
    }

    fn at(hour: u32, minute: u32) -> TimeOfDay {
        TimeOfDay::new(u8::try_from(hour).unwrap(), u8::try_from(minute).unwrap()).unwrap()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Migrated database file with one synthetic chat.
    async fn populated_db(root: &Path) -> SqliteStorage {
        let db = SqliteStorage::open(&root.join("data/bot.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        sqlx::query(
            "INSERT INTO chats (chat_id, kind, created_at, updated_at) \
             VALUES (-100500, 'group', 1, 1)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        db
    }

    async fn count(db: &SqliteStorage, table: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn integrity(db: &SqliteStorage) -> String {
        sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    // --- names --------------------------------------------------------

    #[test]
    fn snapshot_names_round_trip() {
        let name = snapshot_file_name(now(), BackupReason::Daily);
        assert_eq!(name, "bot-20260314-120000.sqlite");
        assert_eq!(parse_snapshot_name(&name), Some(now()));
        let pre = snapshot_file_name(now(), BackupReason::PreMigration);
        assert_eq!(pre, "bot-20260314-120000-pre-migrate.sqlite");
        assert_eq!(parse_snapshot_name(&pre), Some(now()));
    }

    #[test]
    fn foreign_names_are_not_snapshots() {
        for name in [
            "bot.sqlite",
            "bot-20260314-120000.sqlite-wal",
            "bot-20260314-120000.db",
            "bot-20261314-120000.sqlite",
            "bot-+2026314-120000.sqlite",
            "bot-20260314-120000-manual.sqlite",
            "xbot-20260314-120000.sqlite",
            ".tmp-20260314-120000-1.sqlite",
            "bot-20260314-1200.sqlite",
        ] {
            assert_eq!(parse_snapshot_name(name), None, "{name}");
        }
        assert!(is_temp_name(&temp_file_name(now())));
    }

    // --- rotation -----------------------------------------------------

    fn daily(count: i64) -> Vec<DateTime<Utc>> {
        (0..count).map(|d| now() - TimeDelta::days(d)).collect()
    }

    #[test]
    fn rotation_keeps_14_newest() {
        let times = daily(20);
        let removed = plan_rotation(&times, None, non_zero(14), non_zero(30), now());
        assert_eq!(removed, (14..20).collect::<Vec<_>>());
    }

    #[test]
    fn rotation_removes_snapshots_older_than_max_age() {
        let times = daily(10);
        // Ages 0..=3 days are kept; 4..9 days are older than 3 days.
        let removed = plan_rotation(&times, None, non_zero(14), non_zero(3), now());
        assert_eq!(removed, (4..10).collect::<Vec<_>>());
    }

    #[test]
    fn rotation_never_removes_the_newest_snapshot() {
        let old = vec![now() - TimeDelta::days(40), now() - TimeDelta::days(41)];
        assert_eq!(
            plan_rotation(&old, None, non_zero(14), non_zero(14), now()),
            vec![1]
        );
        let shuffled = vec![
            now() - TimeDelta::days(50),
            now() - TimeDelta::days(30),
            now() - TimeDelta::days(60),
        ];
        assert_eq!(
            plan_rotation(&shuffled, None, non_zero(1), non_zero(14), now()),
            vec![0, 2]
        );
    }

    proptest! {
        #[test]
        fn rotation_invariants(
            ages in proptest::collection::vec(-5i64..400, 0..40),
            keep in 1u32..20,
            max_age in 1u32..30,
        ) {
            let times: Vec<DateTime<Utc>> =
                ages.iter().map(|h| now() - TimeDelta::hours(*h)).collect();
            let removed = plan_rotation(&times, None, non_zero(keep), non_zero(max_age), now());
            let kept = times.len() - removed.len();
            prop_assert!(kept <= keep as usize);
            if !times.is_empty() {
                prop_assert!(kept >= 1);
                let newest = times.iter().max().unwrap();
                prop_assert!(times
                    .iter()
                    .enumerate()
                    .any(|(i, t)| t == newest && !removed.contains(&i)));
            }
            for index in &removed {
                prop_assert!(*index < times.len());
            }
        }

        #[test]
        fn rotation_never_removes_fresh_snapshot_invariant(
            ages in proptest::collection::vec(-48i64..400, 1..40),
            fresh_seed in 0usize..40,
            keep in 1u32..20,
            max_age in 1u32..30,
        ) {
            let times: Vec<DateTime<Utc>> =
                ages.iter().map(|h| now() - TimeDelta::hours(*h)).collect();
            let fresh = fresh_seed % times.len();
            let removed = plan_rotation(&times, Some(fresh), non_zero(keep), non_zero(max_age), now());
            prop_assert!(!removed.contains(&fresh));
            prop_assert!(times.len() - removed.len() <= keep as usize);
        }
    }

    #[test]
    fn rotation_on_disk_ignores_foreign_files_and_drops_stale_temps() {
        let dir = TempDir::new().unwrap();
        for day in 0..16 {
            let name = snapshot_file_name(now() - TimeDelta::days(day), BackupReason::Daily);
            fs::write(dir.path().join(name), b"x").unwrap();
        }
        fs::write(dir.path().join("notes.txt"), b"keep me").unwrap();
        let stale = dir.path().join(".tmp-20260101-000000-1.sqlite");
        fs::write(&stale, b"x").unwrap();
        // The temp file's mtime is the real time, after the fixed `now()`: not
        // stale yet; two hours later it is.
        let fresh_now = Utc::now();
        let removed = rotate(dir.path(), None, non_zero(14), non_zero(30), now()).unwrap();
        assert_eq!(removed, 2);
        assert!(stale.exists(), "temp files younger than an hour are kept");
        rotate(
            dir.path(),
            None,
            non_zero(14),
            non_zero(3650),
            fresh_now + TimeDelta::hours(2),
        )
        .unwrap();
        assert!(!stale.exists());
        let left = names(dir.path());
        assert!(left.contains(&"notes.txt".to_owned()));
        assert_eq!(
            left.iter()
                .filter(|n| parse_snapshot_name(n).is_some())
                .count(),
            14
        );
        assert!(left.contains(&snapshot_file_name(now(), BackupReason::Daily)));
    }

    // --- daily catch-up -----------------------------------------------

    #[test]
    fn daily_due_without_any_backup() {
        assert!(is_daily_backup_due(now(), None, None, at(3, 30)));
    }

    #[test]
    fn daily_due_after_24_hours() {
        let last = now() - TimeDelta::hours(24);
        assert!(is_daily_backup_due(now(), Some(last), None, at(23, 0)));
        let recent = now() - TimeDelta::hours(23);
        assert!(!is_daily_backup_due(now(), Some(recent), None, at(23, 0)));
    }

    #[test]
    fn restart_after_daily_at_takes_snapshot_on_first_tick() {
        // The last snapshot was a manual one yesterday at 10:00; the bot was
        // down at 03:30 and starts at 03:31: the first tick takes it.
        let day = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
        let last = day - TimeDelta::hours(14);
        let first_tick = day + TimeDelta::minutes(3 * 60 + 31);
        assert!(is_daily_backup_due(first_tick, Some(last), None, at(3, 30)));
        let before_slot = day + TimeDelta::minutes(3 * 60 + 29);
        assert!(!is_daily_backup_due(
            before_slot,
            Some(last),
            None,
            at(3, 30)
        ));
        let exactly = day + TimeDelta::minutes(3 * 60 + 30);
        assert!(is_daily_backup_due(exactly, Some(last), None, at(3, 30)));
    }

    #[test]
    fn no_second_snapshot_on_the_same_day() {
        let day = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
        let taken = day + TimeDelta::minutes(3 * 60 + 30) + TimeDelta::seconds(5);
        for later in [taken + TimeDelta::minutes(1), day + TimeDelta::hours(23)] {
            assert!(!is_daily_backup_due(later, Some(taken), None, at(3, 30)));
        }
        // The next day after the slot it is due again.
        let next = day + TimeDelta::hours(24) + TimeDelta::minutes(3 * 60 + 30);
        assert!(is_daily_backup_due(next, Some(taken), None, at(3, 30)));
    }

    #[test]
    fn failed_backup_is_retried_at_most_every_10_minutes() {
        let failed = now() - TimeDelta::minutes(5);
        assert!(!is_daily_backup_due(now(), None, Some(failed), at(3, 30)));
        let failed = now() - TimeDelta::minutes(10);
        assert!(is_daily_backup_due(now(), None, Some(failed), at(3, 30)));
        // A failure "in the future" (clock went back) does not block.
        let future = now() + TimeDelta::minutes(5);
        assert!(is_daily_backup_due(now(), None, Some(future), at(3, 30)));
    }

    #[test]
    fn backup_in_the_future_does_not_suppress_snapshots() {
        let future = now() + TimeDelta::hours(5);
        assert!(is_daily_backup_due(now(), Some(future), None, at(3, 30)));
    }

    // --- snapshot -----------------------------------------------------

    #[tokio::test]
    async fn snapshot_is_a_consistent_copy_with_mode_0600() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let snapshot = take_snapshot(&db, &settings(&backups), now(), BackupReason::Cli)
            .await
            .unwrap();
        assert_eq!(snapshot.file_name(), "bot-20260314-120000.sqlite");
        assert_eq!(snapshot.taken_at, now());
        assert!(snapshot.bytes > 0);
        assert_eq!(names(&backups), vec![snapshot.file_name()]);
        #[cfg(unix)]
        {
            assert_eq!(mode(&backups), 0o700);
            assert_eq!(mode(&snapshot.path), 0o600);
        }
        let copy = SqliteStorage::open(&snapshot.path, OpenMode::Existing)
            .await
            .unwrap();
        assert_eq!(count(&copy, "chats").await, 1);
        assert_eq!(integrity(&copy).await, "ok");
        assert!(copy.pending_migrations().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rotation_never_removes_fresh_snapshot() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        fs::create_dir(&backups).unwrap();
        // The clock went back: a snapshot "from the future" is already there.
        let future = backups.join(snapshot_file_name(
            now() + TimeDelta::hours(1),
            BackupReason::Daily,
        ));
        fs::write(&future, b"x").unwrap();
        let config = BackupConfig {
            keep: non_zero(1),
            ..settings(&backups)
        };
        let snapshot = take_snapshot(&db, &config, now(), BackupReason::Daily)
            .await
            .unwrap();
        assert!(
            snapshot.path.exists(),
            "the fresh snapshot was rotated away"
        );
        assert!(!future.exists());
        assert_eq!(snapshot.removed, 1);
        assert_eq!(names(&backups), vec![snapshot.file_name()]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_backup_dir_is_narrowed_to_0700() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        fs::create_dir(&backups).unwrap();
        fs::set_permissions(&backups, fs::Permissions::from_mode(0o755)).unwrap();
        take_snapshot(&db, &settings(&backups), now(), BackupReason::Cli)
            .await
            .unwrap();
        assert_eq!(mode(&backups), 0o700);
    }

    #[tokio::test]
    async fn rotation_runs_after_snapshot_and_keeps_14() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let config = settings(&backups);
        let mut last = None;
        for day in (0..16).rev() {
            let taken = now() - TimeDelta::days(day);
            last = Some(
                take_snapshot(&db, &config, taken, BackupReason::Daily)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(last.unwrap().removed, 1);
        let left = names(&backups);
        assert_eq!(left.len(), 14);
        assert_eq!(
            left.first().map(String::as_str),
            Some("bot-20260301-120000.sqlite")
        );
    }

    #[tokio::test]
    async fn fault_in_any_step_leaves_no_partial_files() {
        for failing in SNAPSHOT_STEPS {
            let root = TempDir::new().unwrap();
            let db = populated_db(root.path()).await;
            let backups = root.path().join("backups");
            let config = settings(&backups);
            let earlier = now() - TimeDelta::days(1);
            let previous = take_snapshot(&db, &config, earlier, BackupReason::Daily)
                .await
                .unwrap();
            let previous_bytes = fs::read(&previous.path).unwrap();

            let error = take_snapshot_with(&db, &config, now(), BackupReason::Daily, |step| {
                if step == failing {
                    Err(io::Error::other("injected"))
                } else {
                    Ok(())
                }
            })
            .await
            .unwrap_err();
            assert!(
                matches!(error, BackupError::Io { step, .. } if step == failing),
                "{failing:?}: {error:?}"
            );
            assert_eq!(error.code(), failing.error_code());

            let left = names(&backups);
            assert!(
                left.iter().all(|n| !is_temp_name(n)),
                "{failing:?}: temp file left: {left:?}"
            );
            assert_eq!(fs::read(&previous.path).unwrap(), previous_bytes);
            let new_name = snapshot_file_name(now(), BackupReason::Daily);
            let renamed = matches!(failing, BackupStep::SyncDir);
            assert_eq!(left.contains(&new_name), renamed, "{failing:?}: {left:?}");
        }
    }

    #[tokio::test]
    async fn backup_dir_that_is_a_file_fails_cleanly() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        fs::write(&backups, b"not a dir").unwrap();
        let error = take_snapshot(&db, &settings(&backups), now(), BackupReason::Cli)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "backup.prepare_dir");
        assert_eq!(fs::read(&backups).unwrap(), b"not a dir");
    }

    #[tokio::test]
    async fn failed_rotation_does_not_fail_the_snapshot() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let snapshot = take_snapshot_with(
            &db,
            &settings(&backups),
            now(),
            BackupReason::Daily,
            |step| {
                if step == BackupStep::Rotate {
                    Err(io::Error::other("injected"))
                } else {
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
        assert!(snapshot.path.exists());
        assert_eq!(snapshot.removed, 0);
    }

    // --- meta and owner -----------------------------------------------

    #[tokio::test]
    async fn outcome_is_recorded_in_meta() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let error = BackupError::Io {
            step: BackupStep::Rename,
            source: io::Error::other("injected"),
        };
        record_outcome(&db, Err(&error)).await.unwrap();
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta(MetaKey::LastBackupError)
                .await
                .unwrap()
                .as_deref(),
            Some("backup.rename")
        );
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            None
        );
        drop(conn);
        let snapshot = Snapshot {
            path: PathBuf::from("bot-20260314-120000.sqlite"),
            taken_at: now(),
            bytes: 1,
            removed: 0,
        };
        record_outcome(&db, Ok(&snapshot)).await.unwrap();
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            Some(now())
        );
        assert_eq!(conn.get_meta(MetaKey::LastBackupError).await.unwrap(), None);
    }

    #[tokio::test]
    async fn owner_serves_concurrent_requests_one_by_one() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let clock = FakeClock::new(now());
        let (handle, task) = spawn_owner(db.clone(), settings(&backups), clock.shared());
        let other = handle.clone();
        let (a, b, c) = tokio::join!(
            handle.snapshot(BackupReason::Cli),
            other.snapshot(BackupReason::Maintainer),
            handle.snapshot(BackupReason::Daily),
        );
        for outcome in [a, b, c] {
            assert_eq!(outcome.unwrap().taken_at, now());
        }
        clock.advance(Duration::from_secs(3600));
        let later = handle.snapshot(BackupReason::Daily).await.unwrap();
        assert_eq!(later.file_name(), "bot-20260314-130000.sqlite");
        drop(handle);
        drop(other);
        task.await.unwrap();
        assert_eq!(names(&backups).len(), 2);
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            Some(now() + TimeDelta::hours(1))
        );
    }

    #[tokio::test]
    async fn owner_records_failure_and_keeps_last_success() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let clock = Arc::new(FakeClock::new(now()));
        let (handle, task) = spawn_owner(db.clone(), settings(&backups), clock.shared());
        handle.snapshot(BackupReason::Daily).await.unwrap();
        fs::remove_dir_all(&backups).unwrap();
        fs::write(&backups, b"x").unwrap();
        clock.advance(Duration::from_secs(60));
        let error = handle.snapshot(BackupReason::Daily).await.unwrap_err();
        assert_eq!(error.code(), "backup.prepare_dir");
        drop(handle);
        task.await.unwrap();
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            Some(now())
        );
        assert_eq!(
            conn.get_meta(MetaKey::LastBackupError)
                .await
                .unwrap()
                .as_deref(),
            Some("backup.prepare_dir")
        );
    }

    #[tokio::test]
    async fn stopped_owner_is_reported() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let clock = FakeClock::new(now());
        let (handle, task) = spawn_owner(db, settings(&root.path().join("b")), clock.shared());
        task.abort();
        let _ = task.await;
        let error = handle.snapshot(BackupReason::Cli).await.unwrap_err();
        assert!(matches!(error, BackupError::OwnerStopped));
        assert_eq!(error.code(), "backup.owner_stopped");
    }

    // --- migrations ---------------------------------------------------

    #[tokio::test]
    async fn pending_migration_on_non_empty_db_takes_snapshot_first() {
        let root = TempDir::new().unwrap();
        let path = root.path().join("bot.sqlite");
        let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE probe (value INTEGER NOT NULL)")
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO probe (value) VALUES (7)")
            .execute(db.pool())
            .await
            .unwrap();
        let backups = root.path().join("backups");
        let outcome = migrate_with_snapshot(&db, &settings(&backups), now())
            .await
            .unwrap();
        assert_eq!(outcome.applied, vec![1]);
        let snapshot = outcome.snapshot.unwrap();
        assert_eq!(
            snapshot.file_name(),
            "bot-20260314-120000-pre-migrate.sqlite"
        );
        // The snapshot holds the state before the migrations.
        let copy = SqliteStorage::open(&snapshot.path, OpenMode::Existing)
            .await
            .unwrap();
        assert_eq!(count(&copy, "probe").await, 1);
        assert_eq!(copy.applied_migrations().await.unwrap(), Vec::<i64>::new());
        // The live database is migrated and the snapshot is in meta.
        assert!(db.pending_migrations().await.unwrap().is_empty());
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            Some(now())
        );
    }

    #[tokio::test]
    async fn fresh_database_is_migrated_without_snapshot() {
        let root = TempDir::new().unwrap();
        let db = SqliteStorage::open(&root.path().join("bot.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        let backups = root.path().join("backups");
        let outcome = migrate_with_snapshot(&db, &settings(&backups), now())
            .await
            .unwrap();
        assert_eq!(outcome.applied, vec![1]);
        assert_eq!(outcome.snapshot, None);
        assert!(!backups.exists());
    }

    #[tokio::test]
    async fn nothing_pending_means_no_snapshot() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        let backups = root.path().join("backups");
        let outcome = migrate_with_snapshot(&db, &settings(&backups), now())
            .await
            .unwrap();
        assert_eq!(outcome.applied, Vec::<i64>::new());
        assert_eq!(outcome.snapshot, None);
        assert!(!backups.exists());
    }

    #[tokio::test]
    async fn failed_snapshot_blocks_migrations() {
        let root = TempDir::new().unwrap();
        let db = SqliteStorage::open(&root.path().join("bot.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE probe (value INTEGER)")
            .execute(db.pool())
            .await
            .unwrap();
        let backups = root.path().join("backups");
        fs::write(&backups, b"x").unwrap();
        let error = migrate_with_snapshot(&db, &settings(&backups), now())
            .await
            .unwrap_err();
        assert!(matches!(error, MigrateError::Snapshot(_)), "{error:?}");
        assert_eq!(db.pending_migrations().await.unwrap(), vec![1]);
    }

    #[tokio::test]
    async fn unknown_applied_migration_fails_without_snapshot() {
        let root = TempDir::new().unwrap();
        let db = populated_db(root.path()).await;
        sqlx::query(
            "INSERT INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (9999, 'from_the_future', 1, x'00', 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let backups = root.path().join("backups");
        let error = migrate_with_snapshot(&db, &settings(&backups), now())
            .await
            .unwrap_err();
        assert!(matches!(error, MigrateError::Storage(_)), "{error:?}");
        assert!(!backups.exists());
    }
}

/// End-to-end tests of `migrate`, `backup` and `healthcheck` through
/// [`crate::cli::dispatch`].
#[cfg(test)]
mod cli_tests {
    use std::path::{Path, PathBuf};

    use chrono::Utc;
    use tempfile::TempDir;

    use crate::cli::{dispatch, Cli, CliError, Command, Exit};
    use crate::storage::meta::MetaKey;
    use crate::storage::sqlite::{OpenMode, SqliteStorage};
    use crate::storage::{MetaRepository, Storage};

    struct Env {
        _root: TempDir,
        config: PathBuf,
        db: PathBuf,
        backups: PathBuf,
    }

    fn toml_path(path: &Path) -> String {
        toml::Value::String(path.to_str().unwrap().to_owned()).to_string()
    }

    fn env() -> Env {
        let root = TempDir::new().unwrap();
        let db = root.path().join("data/bot.sqlite");
        let backups = root.path().join("backups");
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "maintainers = []\n\n[database]\npath = {}\n\n[backup]\ndir = {}\n",
                toml_path(&db),
                toml_path(&backups)
            ),
        )
        .unwrap();
        Env {
            _root: root,
            config,
            db,
            backups,
        }
    }

    fn run(env: &Env, command: Command) -> Result<(), CliError> {
        dispatch(&Cli {
            config: Some(env.config.clone()),
            command,
        })
    }

    fn snapshots(dir: &Path) -> Vec<String> {
        if !dir.exists() {
            return Vec::new();
        }
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn with_db<T>(path: &Path, f: impl AsyncFnOnce(&SqliteStorage) -> T) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let db = SqliteStorage::open(path, OpenMode::Existing).await.unwrap();
                let out = f(&db).await;
                db.close().await;
                out
            })
    }

    #[test]
    fn cli_migrate_creates_database_and_repeats_as_noop() {
        let env = env();
        run(&env, Command::Migrate).unwrap();
        assert!(env.db.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&env.db).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A fresh file has nothing to save: no snapshot.
        assert!(snapshots(&env.backups).is_empty());
        run(&env, Command::Migrate).unwrap();
        assert!(snapshots(&env.backups).is_empty());
        let pending = with_db(&env.db, async |db| db.pending_migrations().await.unwrap());
        assert!(pending.is_empty());
    }

    #[test]
    fn cli_migrate_on_corrupt_file_fails_and_keeps_it() {
        let env = env();
        std::fs::create_dir_all(env.db.parent().unwrap()).unwrap();
        let garbage = b"this is not an sqlite database\n".repeat(200);
        std::fs::write(&env.db, &garbage).unwrap();
        let error = run(&env, Command::Migrate).unwrap_err();
        assert_ne!(error.exit(), Exit::Success);
        assert_eq!(error.exit(), Exit::Failure);
        assert_eq!(std::fs::read(&env.db).unwrap(), garbage);
        assert!(snapshots(&env.backups).is_empty());
    }

    #[test]
    fn cli_migrate_with_invalid_config_fails() {
        let env = env();
        std::fs::write(&env.config, "maintainers = [0]\n").unwrap();
        let error = run(&env, Command::Migrate).unwrap_err();
        assert!(matches!(error, CliError::OpsConfig(_)), "{error:?}");
        assert_eq!(error.exit(), Exit::Failure);
        assert!(!env.db.exists());
    }

    #[test]
    fn cli_backup_without_database_exits_with_code_5() {
        let env = env();
        let error = run(&env, Command::Backup).unwrap_err();
        assert!(matches!(error, CliError::DatabaseMissing), "{error:?}");
        assert_eq!(error.exit(), Exit::DatabaseNotReady);
        assert!(!env.db.exists(), "backup must not create the database");
    }

    #[test]
    fn cli_backup_of_unmigrated_database_exits_with_code_5() {
        let env = env();
        std::fs::create_dir_all(env.db.parent().unwrap()).unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let db = SqliteStorage::open(&env.db, OpenMode::CreateIfMissing)
                    .await
                    .unwrap();
                db.close().await;
            });
        let error = run(&env, Command::Backup).unwrap_err();
        assert!(matches!(error, CliError::PendingMigrations), "{error:?}");
        assert_eq!(error.exit(), Exit::DatabaseNotReady);
    }

    #[test]
    fn cli_backup_writes_snapshot_and_records_meta() {
        let env = env();
        run(&env, Command::Migrate).unwrap();
        run(&env, Command::Backup).unwrap();
        let names = snapshots(&env.backups);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(super::parse_snapshot_name(&names[0]).is_some());
        let (at, error) = with_db(&env.db, async |db| {
            let mut conn = db.session().await.unwrap();
            (
                conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
                conn.get_meta(MetaKey::LastBackupError).await.unwrap(),
            )
        });
        assert!(at.is_some());
        assert_eq!(error, None);
    }

    #[test]
    fn cli_healthcheck_exit_codes() {
        let env = env();
        // No database: unhealthy with exit 1 (not 5: Docker reserves it).
        let error = run(&env, Command::Healthcheck).unwrap_err();
        assert!(matches!(error, CliError::Unhealthy(_)), "{error:?}");
        assert_eq!(error.exit(), Exit::Failure);
        assert!(!env.db.exists(), "healthcheck must not create the database");

        run(&env, Command::Migrate).unwrap();
        run(&env, Command::Backup).unwrap();
        // Backup is fresh, but the scheduler never ticked.
        let error = run(&env, Command::Healthcheck).unwrap_err();
        assert_eq!(error.exit(), Exit::Failure);
        assert!(error.to_string().contains("tick: never"), "{error}");

        let now = Utc::now();
        with_db(&env.db, async |db| {
            let mut conn = db.session().await.unwrap();
            conn.set_meta_time(MetaKey::LastTickAt, now).await.unwrap();
        });
        run(&env, Command::Healthcheck).unwrap();

        // Tick 4 minutes ago: unhealthy again.
        with_db(&env.db, async |db| {
            let mut conn = db.session().await.unwrap();
            conn.set_meta_time(MetaKey::LastTickAt, now - chrono::TimeDelta::minutes(4))
                .await
                .unwrap();
        });
        let error = run(&env, Command::Healthcheck).unwrap_err();
        assert_eq!(error.exit(), Exit::Failure);
    }

    #[test]
    fn cli_healthcheck_without_config_exits_with_1() {
        let env = env();
        std::fs::remove_file(&env.config).unwrap();
        let error = run(&env, Command::Healthcheck).unwrap_err();
        assert!(matches!(error, CliError::Unhealthy(_)), "{error:?}");
        assert_eq!(error.exit(), Exit::Failure);
    }
}
