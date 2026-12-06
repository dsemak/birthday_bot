//! SQLite backend of the storage.
//!
//! Connections use WAL, `synchronous=FULL`, foreign keys and `secure_delete`;
//! write transactions use `BEGIN IMMEDIATE`. The database file is 0600 and
//! its directory 0700.

mod birthdays;
mod change_log;
mod chats;
mod deliveries;
mod dialogs;
mod error;
mod meta;
mod session;
#[cfg(test)]
mod tests;

use std::borrow::Cow;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use chrono::NaiveDate;
use sqlx::error::BoxDynError;
use sqlx::migrate::{Migration, MigrationSource, MigrationType, Migrator};
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Connection as _, Sqlite, SqliteConnection};

use self::error::{migrate_error, open_error, query_error};
use self::session::{SqliteReadTransaction, SqliteSession, SqliteTransaction};
use super::{Integrity, Storage, StorageError};

/// Maximum number of pooled connections.
const MAX_CONNECTIONS: u32 = 4;

/// `busy_timeout` of every connection.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Maximum [`SqliteStorage::close_pool`] rounds.
const CLOSE_ROUNDS: u32 = 100;

/// Pause between [`SqliteStorage::close_pool`] rounds.
const CLOSE_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Mode of the database file.
const DB_FILE_MODE: u32 = 0o600;

/// Mode of a database directory created by [`SqliteStorage::open`].
const DB_DIR_MODE: u32 = 0o700;

/// Embedded migrations `(version, description, sql)`, named as
/// `sqlx::migrate!` would; a test checks every file in `migrations/` is listed.
const EMBEDDED_MIGRATIONS: &[(i64, &str, &str)] =
    &[(1, "init", include_str!("../../../migrations/0001_init.sql"))];

/// Format of local dates in the database (`TEXT 'YYYY-MM-DD'`).
const DATE_FORMAT: &str = "%Y-%m-%d";

/// How [`SqliteStorage::open`] treats a missing database file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    /// A missing file is [`StorageError::DatabaseMissing`]; nothing is created.
    Existing,
    /// A missing file and its directory are created.
    CreateIfMissing,
}

/// Write transaction opened with `BEGIN IMMEDIATE`.
type WriteTx = sqlx::Transaction<'static, Sqlite>;

/// Handle to the SQLite database (a connection pool).
#[derive(Debug, Clone)]
pub struct SqliteStorage {
    pool: SqlitePool,
}

impl SqliteStorage {
    /// Opens the database at `path` without migrating it. Permissions weaker
    /// than 0600 are logged and fixed; a non-SQLite file is
    /// [`StorageError::Open`] and is left unchanged.
    pub async fn open(path: &Path, mode: OpenMode) -> Result<Self, StorageError> {
        match mode {
            OpenMode::Existing => {
                if !path.exists() {
                    return Err(StorageError::DatabaseMissing {
                        path: path.to_path_buf(),
                    });
                }
            }
            OpenMode::CreateIfMissing => create_db_file(path)?,
        }
        secure_file(path)?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(false);
        let pool = SqlitePoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .connect_with(connection_options(options))
            .await
            .map_err(open_error)?;
        // An old deployment may have left WAL and SHM files readable.
        for suffix in ["-wal", "-shm"] {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            let side = PathBuf::from(side);
            if side.exists() {
                secure_file(&side)?;
            }
        }
        Ok(Self { pool })
    }

    /// Opens an unmigrated in-memory database for tests. The pool has a
    /// single connection, so holding a transaction while acquiring another
    /// connection deadlocks.
    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self, StorageError> {
        let options = <SqliteConnectOptions as std::str::FromStr>::from_str("sqlite::memory:")
            .map_err(open_error)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(connection_options(options))
            .await
            .map_err(open_error)?;
        Ok(Self { pool })
    }

    /// The underlying pool, for raw SQL in tests.
    #[cfg(test)]
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Borrows a connection from the pool.
    async fn conn(&self) -> Result<PoolConnection<Sqlite>, StorageError> {
        self.pool.acquire().await.map_err(query_error)
    }

    /// Opens a write transaction with `BEGIN IMMEDIATE`; a concurrent writer
    /// waits up to [`BUSY_TIMEOUT`].
    async fn write_tx(&self) -> Result<WriteTx, StorageError> {
        self.pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(query_error)
    }

    /// Closes the pool, waiting for borrowed connections to return.
    ///
    /// `SqlitePool::close` can miss a connection returned mid-close, which
    /// would keep `-wal`/`-shm` alive, so the close is repeated until empty.
    async fn close_pool(&self) {
        for _ in 0..CLOSE_ROUNDS {
            self.pool.close().await;
            if self.pool.size() == 0 {
                return;
            }
            tokio::time::sleep(CLOSE_RETRY_DELAY).await;
        }
        tracing::warn!(
            event = "db_close_incomplete",
            open_connections = self.pool.size(),
            "database connections are still open after close"
        );
    }
}

impl Storage for SqliteStorage {
    type Session = SqliteSession;
    type Transaction = SqliteTransaction;
    type ReadTransaction = SqliteReadTransaction;

    async fn session(&self) -> Result<Self::Session, StorageError> {
        self.conn().await.map(SqliteSession)
    }

    async fn begin(&self) -> Result<Self::Transaction, StorageError> {
        self.write_tx().await.map(SqliteTransaction)
    }

    async fn begin_read(&self) -> Result<Self::ReadTransaction, StorageError> {
        self.pool
            .begin()
            .await
            .map(SqliteReadTransaction)
            .map_err(query_error)
    }

    /// Fails with [`StorageError::Migrate`] on an applied migration unknown
    /// to this binary: an older binary must not run on a newer schema.
    async fn migrate(&self) -> Result<(), StorageError> {
        let migrator = migrator().await?;
        migrator.run(&self.pool).await.map_err(migrate_error)
    }

    /// Read-only: a missing migrations table is not created.
    async fn pending_migrations(&self) -> Result<Vec<i64>, StorageError> {
        let applied = self.applied_migrations().await?;
        Ok(EMBEDDED_MIGRATIONS
            .iter()
            .map(|(version, _, _)| *version)
            .filter(|version| !applied.contains(version))
            .collect())
    }

    async fn applied_migrations(&self) -> Result<Vec<i64>, StorageError> {
        let mut conn = self.conn().await?;
        let exists: Option<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
        )
        .fetch_optional(&mut *conn)
        .await
        .map_err(query_error)?;
        if exists.is_none() {
            return Ok(Vec::new());
        }
        let versions: Vec<i64> = sqlx::query_scalar(
            "SELECT version FROM _sqlx_migrations WHERE success = 1 ORDER BY version",
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(query_error)?;
        Ok(versions)
    }

    async fn check_integrity(&self) -> Result<Integrity, StorageError> {
        // A check that cannot run means the file is unusable.
        let checks: Vec<String> = sqlx::query_scalar("PRAGMA quick_check")
            .fetch_all(&self.pool)
            .await
            .map_err(open_error)?;
        if checks.iter().map(String::as_str).eq(["ok"]) {
            Ok(Integrity::Ok)
        } else {
            Ok(Integrity::Damaged {
                problems: checks.len(),
            })
        }
    }

    async fn is_empty(&self) -> Result<bool, StorageError> {
        let has_tables: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%')",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(query_error)?;
        Ok(!has_tables)
    }

    async fn snapshot_to(&self, path: &Path) -> Result<(), StorageError> {
        // SQLite takes the target as text; never pass a path lossily.
        let target = path.to_str().ok_or_else(|| StorageError::Io {
            context: "snapshot path",
            source: io::Error::new(io::ErrorKind::InvalidInput, "path is not valid UTF-8"),
        })?;
        sqlx::query("VACUUM INTO ?")
            .bind(target)
            .execute(&self.pool)
            .await
            .map_err(query_error)?;
        Ok(())
    }

    async fn size_bytes(&self) -> Result<u64, StorageError> {
        let mut conn = self.conn().await?;
        let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
            .fetch_one(&mut *conn)
            .await
            .map_err(query_error)?;
        let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
            .fetch_one(&mut *conn)
            .await
            .map_err(query_error)?;
        let to_count = |value: i64| u64::try_from(value).unwrap_or(0);
        Ok(to_count(page_count).saturating_mul(to_count(page_size)))
    }

    /// Checkpoints the WAL and truncates it to zero bytes.
    ///
    /// `secure_delete` zeroes only the main file; old WAL frames still hold
    /// deleted content. Failures are logged; the next checkpoint catches up.
    async fn scrub_deleted(&self) {
        let result = match self.pool.acquire().await {
            Ok(mut conn) => checkpoint(&mut conn).await,
            Err(err) => Err(query_error(err)),
        };
        if let Err(err) = result {
            tracing::warn!(
                event = "wal_checkpoint_failed",
                error_code = err.context(),
                "wal checkpoint after a deletion failed: {err}"
            );
        }
    }

    fn close(&self) -> impl Future<Output = ()> + Send {
        self.close_pool()
    }

    /// Closes the pool, then checkpoints on one dedicated connection so no
    /// `-wal`/`-shm` remain.
    ///
    /// Pool connections closing concurrently may all miss the exclusive lock
    /// needed to remove the WAL; the dedicated last connection gets it.
    async fn close_and_flush(&self) -> Result<(), StorageError> {
        let options = self.pool.connect_options();
        self.close_pool().await;
        let mut conn = SqliteConnection::connect_with(&options)
            .await
            .map_err(open_error)?;
        let checkpoint = checkpoint(&mut conn).await;
        let closed = conn
            .close()
            .await
            .map_err(|error| StorageError::Query(Box::new(error)));
        checkpoint.and(closed)
    }
}

/// Runs `PRAGMA wal_checkpoint(TRUNCATE)`; an incomplete checkpoint is
/// logged, not an error.
async fn checkpoint(conn: &mut SqliteConnection) -> Result<(), StorageError> {
    // `fetch_all` runs to completion, so no read transaction stays open.
    let rows: Vec<(i64, i64, i64)> = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_all(&mut *conn)
        .await
        .map_err(query_error)?;
    if rows.iter().any(|(busy, _, _)| *busy != 0) {
        tracing::warn!(
            event = "wal_checkpoint_incomplete",
            "wal checkpoint did not complete: the database is in use"
        );
    }
    Ok(())
}

/// Builds a migrator from [`EMBEDDED_MIGRATIONS`].
async fn migrator() -> Result<Migrator, StorageError> {
    Migrator::new(EmbeddedMigrations)
        .await
        .map_err(migrate_error)
}

#[derive(Debug)]
struct EmbeddedMigrations;

impl MigrationSource<'static> for EmbeddedMigrations {
    fn resolve(
        self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Migration>, BoxDynError>> + Send + 'static>> {
        Box::pin(async {
            Ok(EMBEDDED_MIGRATIONS
                .iter()
                .map(|(version, description, sql)| {
                    Migration::new(
                        *version,
                        Cow::Borrowed(*description),
                        MigrationType::Simple,
                        Cow::Borrowed(*sql),
                        false,
                    )
                })
                .collect())
        })
    }
}

fn connection_options(options: SqliteConnectOptions) -> SqliteConnectOptions {
    options
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .pragma("temp_store", "MEMORY")
        // Zero deleted content so forgotten records do not linger in free pages.
        .pragma("secure_delete", "ON")
        // Truncate the WAL on checkpoint so deleted content does not linger in its tail.
        .pragma("journal_size_limit", "0")
}

/// Creates the parent directory (0700) and an empty file (0600) if missing.
fn create_db_file(path: &Path) -> Result<(), StorageError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            create_dir(parent)?;
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(DB_FILE_MODE);
    }
    match options.open(path) {
        Ok(_) => {
            tracing::info!(event = "db_created", "database file created");
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(io_error("create database file", error)),
    }
}

fn create_dir(path: &Path) -> Result<(), StorageError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(DB_DIR_MODE);
    }
    builder
        .create(path)
        .map_err(|error| io_error("create database directory", error))
}

/// Logs and fixes group or other access to `path`.
fn secure_file(path: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(path)
            .map_err(|error| io_error("read database file permissions", error))?;
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                event = "db_permissions_fixed",
                mode = format_args!("{mode:o}"),
                "database file permissions are too wide, setting 0600"
            );
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(DB_FILE_MODE))
                .map_err(|error| io_error("fix database file permissions", error))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn io_error(context: &'static str, source: io::Error) -> StorageError {
    StorageError::Io { context, source }
}

/// Formats a local date for storage.
fn format_date(date: NaiveDate) -> String {
    date.format(DATE_FORMAT).to_string()
}

/// Parses a stored local date; `column` names it in the error.
fn parse_date(value: &str, column: &'static str) -> Result<NaiveDate, StorageError> {
    NaiveDate::parse_from_str(value, DATE_FORMAT).map_err(|_| StorageError::CorruptValue { column })
}
