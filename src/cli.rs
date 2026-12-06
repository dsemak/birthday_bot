//! Command-line interface: subcommands and exit codes.
//!
//! Exit codes are an operations contract (see [`Exit`]). `healthcheck`
//! exits only with 0 or 1, as Docker `HEALTHCHECK` requires.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use crate::storage::sqlite::{OpenMode, SqliteStorage};
use crate::storage::Storage;

/// Exit status of a CLI invocation; the numeric values are stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Exit {
    /// Code 0.
    Success,
    /// Generic failure (code 1).
    Failure,
    /// Invalid command line, also from `clap` itself (code 2).
    Usage,
    /// Database missing or not migrated; run `migrate` first (code 5).
    DatabaseNotReady,
}

impl Exit {
    /// Numeric process exit code.
    pub const fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Failure => 1,
            Self::Usage => 2,
            Self::DatabaseNotReady => 5,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(exit.code())
    }
}

/// Parsed command line of `birthday_bot`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "birthday_bot",
    version,
    about = "Telegram bot that reminds chats about birthdays",
    propagate_version = true
)]
pub struct Cli {
    /// Path to the TOML config file; default locations when omitted.
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Subcommand to execute.
    #[command(subcommand)]
    pub command: Command,
}

/// Subcommands of `birthday_bot`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
#[non_exhaustive]
pub enum Command {
    /// Run the bot (long polling) and the reminder scheduler.
    Run(RunArgs),
    /// Create the database if needed and apply pending migrations; a
    /// snapshot is taken before migrating a non-empty database.
    Migrate,
    /// Take an online snapshot of the database now.
    Backup,
    /// Exit with code 0 when the last tick and the last backup are fresh.
    Healthcheck,
}

/// Arguments of `run`.
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct RunArgs {
    /// Allow creating an empty database on the first start. Without this
    /// flag `run` refuses to start when the database file is missing.
    #[arg(long)]
    pub init: bool,
}

/// Error returned by [`dispatch`]; printed to stderr as is, so it never
/// contains personal data or secrets.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CliError {
    /// Config cannot be loaded or is invalid.
    #[error("{0}")]
    OpsConfig(#[source] crate::config::ConfigError),
    /// Async runtime cannot start.
    #[error("не удалось запустить async runtime: {0}")]
    OpsRuntime(#[source] std::io::Error),
    /// Logging cannot be set up.
    #[error("не удалось настроить логирование: {0}")]
    OpsLogging(#[source] crate::logging::LoggingError),
    /// Database file does not exist.
    #[error("файл базы данных не найден: сначала выполните `birthday_bot migrate`")]
    DatabaseMissing,
    /// Database has unapplied migrations.
    #[error("в базе данных есть непримененные миграции: сначала выполните `birthday_bot migrate`")]
    PendingMigrations,
    /// Database cannot be opened or inspected.
    #[error("ошибка базы данных: {0}")]
    Database(#[source] crate::storage::StorageError),
    /// Pre-migration snapshot or a migration failed.
    #[error("миграция не выполнена: {0}")]
    Migrate(#[source] crate::ops::backup::MigrateError),
    /// Snapshot failed.
    #[error("бэкап не выполнен: {0}")]
    Backup(#[source] crate::ops::backup::BackupError),
    /// Bot is unhealthy or its state cannot be read; always exit code 1.
    #[error("healthcheck: {0}")]
    Unhealthy(String),
    /// Bot failed to start or stopped with an error.
    #[error(transparent)]
    Run(crate::app::RunError),
}

impl CliError {
    /// Exit status for this error.
    pub const fn exit(&self) -> Exit {
        match self {
            Self::Run(error) => error.exit(),
            Self::DatabaseMissing | Self::PendingMigrations => Exit::DatabaseNotReady,
            Self::OpsConfig(_)
            | Self::OpsRuntime(_)
            | Self::OpsLogging(_)
            | Self::Database(_)
            | Self::Migrate(_)
            | Self::Backup(_)
            | Self::Unhealthy(_) => Exit::Failure,
        }
    }
}

/// Executes the parsed command line.
///
/// # Errors
///
/// Returns [`CliError`] when the subcommand fails.
pub fn dispatch(cli: &Cli) -> Result<(), CliError> {
    match &cli.command {
        Command::Migrate => migrate_command(cli),
        Command::Backup => backup_command(cli),
        Command::Healthcheck => healthcheck_command(cli),
        Command::Run(args) => crate::app::run(cli.config.as_deref(), args).map_err(CliError::Run),
    }
}

/// Loads the config for ops subcommands; none of them needs the bot token.
fn load_ops_config(cli: &Cli) -> Result<crate::config::Config, CliError> {
    let env = crate::config::EnvSnapshot::from_process();
    crate::config::Config::load(cli.config.as_deref(), &env).map_err(CliError::OpsConfig)
}

/// Single-threaded runtime for the short-lived ops subcommands.
fn ops_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(CliError::OpsRuntime)
}

/// Installs the logger; one installed earlier (tests) is kept.
fn init_ops_logging(config: &crate::config::Config) -> Result<(), CliError> {
    match crate::logging::init(&config.logging.settings()) {
        Ok(()) | Err(crate::logging::LoggingError::AlreadyInitialized(_)) => Ok(()),
        Err(error) => Err(CliError::OpsLogging(error)),
    }
}

/// Writes a result line to stdout; a failed write (EPIPE) is ignored.
fn ops_report(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// `migrate`: snapshot of a non-empty database, then pending migrations.
fn migrate_command(cli: &Cli) -> Result<(), CliError> {
    use crate::clock::Clock as _;

    let config = load_ops_config(cli)?;
    init_ops_logging(&config)?;
    let clock = crate::clock::SystemClock::new();
    let outcome = ops_runtime()?.block_on(async {
        let db = SqliteStorage::open(&config.database.path, OpenMode::CreateIfMissing)
            .await
            .map_err(CliError::Database)?;
        let outcome =
            crate::ops::backup::migrate_with_snapshot(&db, &config.backup, clock.now_utc()).await;
        // No -wal/-shm may stay next to the database after a one-shot command;
        // a migration error takes precedence over a checkpoint one.
        let closed = db.close_and_flush().await;
        let outcome = outcome.map_err(CliError::Migrate)?;
        closed.map_err(CliError::Database)?;
        Ok::<_, CliError>(outcome)
    })?;
    let snapshot = outcome
        .snapshot
        .as_ref()
        .map_or_else(|| "нет".to_owned(), crate::ops::backup::Snapshot::file_name);
    ops_report(&format!(
        "миграций применено: {}; снапшот перед миграцией: {snapshot}",
        outcome.applied.len()
    ));
    Ok(())
}

/// `backup`: goes through the backup owner task, the only writer of the
/// backup directory, so it cannot race the bot's own snapshots.
fn backup_command(cli: &Cli) -> Result<(), CliError> {
    let config = load_ops_config(cli)?;
    init_ops_logging(&config)?;
    let snapshot = ops_runtime()?.block_on(async {
        let db = open_existing_db(&config.database.path).await?;
        if !db
            .pending_migrations()
            .await
            .map_err(CliError::Database)?
            .is_empty()
        {
            db.close().await;
            return Err(CliError::PendingMigrations);
        }
        let (handle, task) = crate::ops::backup::spawn_owner(
            db.clone(),
            config.backup.clone(),
            crate::clock::SystemClock::shared(),
        );
        let outcome = handle.snapshot(crate::ops::backup::BackupReason::Cli).await;
        drop(handle);
        // A panic in the owner already became `OwnerStopped` for the request.
        // The join error payload is not logged: it may contain personal data.
        if task.await.is_err() {
            tracing::error!(
                event = "backup_owner_panic",
                "backup owner ended abnormally"
            );
        }
        db.close().await;
        outcome.map_err(CliError::Backup)
    })?;
    ops_report(&format!(
        "снапшот: {} ({} байт), удалено старых: {}",
        snapshot.file_name(),
        snapshot.bytes,
        snapshot.removed
    ));
    Ok(())
}

/// `healthcheck`: 0 when the last tick is at most 3 min old and the last
/// backup at most 26 h old; any failure exits with 1.
fn healthcheck_command(cli: &Cli) -> Result<(), CliError> {
    use crate::clock::Clock as _;

    let config = load_ops_config(cli).map_err(|error| CliError::Unhealthy(error.to_string()))?;
    let now = crate::clock::SystemClock::new().now_utc();
    let runtime = ops_runtime().map_err(|error| CliError::Unhealthy(error.to_string()))?;
    let report = runtime
        .block_on(async {
            let db = open_existing_db(&config.database.path).await?;
            let report = crate::ops::health::check(&db, now).await;
            db.close().await;
            report.map_err(CliError::Database)
        })
        .map_err(|error| CliError::Unhealthy(error.to_string()))?;
    if report.is_healthy() {
        ops_report(&report.to_string());
        Ok(())
    } else {
        Err(CliError::Unhealthy(report.to_string()))
    }
}

/// Opens an existing database without creating one.
async fn open_existing_db(path: &std::path::Path) -> Result<SqliteStorage, CliError> {
    match SqliteStorage::open(path, OpenMode::Existing).await {
        Ok(db) => Ok(db),
        Err(crate::storage::StorageError::DatabaseMissing { .. }) => Err(CliError::DatabaseMissing),
        Err(error) => Err(CliError::Database(error)),
    }
}

/// Executes the parsed command line and returns the exit code; errors go
/// to stderr.
pub fn execute(cli: &Cli) -> ExitCode {
    match dispatch(cli) {
        Ok(()) => Exit::Success.into(),
        Err(err) => {
            // Ignore a failed stderr write (EPIPE): `eprintln!` would panic, and the
            // exit code still reports the failure.
            let _ = writeln!(std::io::stderr(), "birthday_bot: {err}");
            err.exit().into()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use clap::error::ErrorKind;
    use clap::CommandFactory;
    use proptest::prelude::*;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("birthday_bot").chain(args.iter().copied()))
    }

    fn usage_error(args: &[&str]) -> clap::Error {
        match parse(args) {
            Ok(cli) => panic!("expected a usage error for {args:?}, got {cli:?}"),
            Err(err) => err,
        }
    }

    #[test]
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn cli_exposes_exactly_the_documented_subcommands() {
        let names: BTreeSet<String> = Cli::command()
            .get_subcommands()
            .map(|cmd| cmd.get_name().to_owned())
            .collect();
        let expected: BTreeSet<String> = ["run", "migrate", "backup", "healthcheck"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn exit_codes_are_stable() {
        assert_eq!(Exit::Success.code(), 0);
        assert_eq!(Exit::Failure.code(), 1);
        assert_eq!(Exit::Usage.code(), 2);
        assert_eq!(Exit::DatabaseNotReady.code(), 5);
    }

    #[test]
    fn missing_subcommand_is_usage_error() {
        let err = usage_error(&[]);
        assert_eq!(err.exit_code(), i32::from(Exit::Usage.code()));
    }

    #[test]
    fn global_config_flag_is_accepted_before_and_after_subcommand() {
        let before = parse(&["--config", "/etc/bb.toml", "migrate"]).unwrap();
        let after = parse(&["migrate", "--config", "/etc/bb.toml"]).unwrap();
        assert_eq!(before.config.as_deref(), Some(Path::new("/etc/bb.toml")));
        assert_eq!(before, after);
        assert_eq!(parse(&["backup"]).unwrap().config, None);
    }

    #[test]
    fn run_init_flag_is_opt_in() {
        let plain = parse(&["run"]).unwrap();
        assert_eq!(plain.command, Command::Run(RunArgs { init: false }));
        let init = parse(&["run", "--init"]).unwrap();
        assert_eq!(init.command, Command::Run(RunArgs { init: true }));
    }

    #[test]
    fn init_flag_belongs_to_run_only() {
        for sub in ["migrate", "backup", "healthcheck"] {
            let err = usage_error(&[sub, "--init"]);
            assert_eq!(err.kind(), ErrorKind::UnknownArgument, "{sub}");
            assert_eq!(err.exit_code(), i32::from(Exit::Usage.code()));
        }
    }

    #[test]
    fn cli_has_no_webhook_options() {
        let mut names = Vec::new();
        let root = Cli::command();
        for cmd in std::iter::once(&root).chain(root.get_subcommands()) {
            names.push(cmd.get_name().to_owned());
            names.extend(cmd.get_arguments().map(|a| a.get_id().to_string()));
        }
        assert!(
            names.iter().all(|n| !n.to_lowercase().contains("webhook")),
            "{names:?}"
        );
        let err = usage_error(&["run", "--webhook-url", "https://example.invalid"]);
        assert_eq!(err.kind(), ErrorKind::UnknownArgument);
    }

    #[test]
    fn version_flag_prints_crate_version() {
        let err = usage_error(&["--version"]);
        assert_eq!(err.kind(), ErrorKind::DisplayVersion);
        assert_eq!(err.exit_code(), 0);
        assert_eq!(
            Cli::command().get_version(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    proptest! {
        #[test]
        fn parsing_arbitrary_arguments_never_panics(
            args in proptest::collection::vec(any::<String>(), 0..8)
        ) {
            let argv = std::iter::once("birthday_bot".to_owned()).chain(args);
            let _ = Cli::try_parse_from(argv);
        }

        #[test]
        fn parsing_flag_like_arguments_never_panics(
            args in proptest::collection::vec(
                prop_oneof![
                    Just("run".to_owned()),
                    Just("migrate".to_owned()),
                    Just("--config".to_owned()),
                    Just("--init".to_owned()),
                    Just("--".to_owned()),
                    "[-a-z=]{0,12}",
                ],
                0..10,
            )
        ) {
            let argv = std::iter::once("birthday_bot".to_owned()).chain(args);
            let _ = Cli::try_parse_from(argv);
        }
    }
}
