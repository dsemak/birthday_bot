//! Assembly and lifecycle of `birthday_bot run`.
//!
//! The scheduler starts only after `getMe` succeeds, so a bad token or an
//! unreachable Bot API creates no failed deliveries; its fatal failure stops
//! the whole process. One shutdown (signal, dispatcher end or fatal error)
//! stops every task within 8 s, under the 10 s of `docker stop`.

use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt;
use secrecy::{ExposeSecret, SecretString};
use teloxide::adaptors::throttle::Limits;
use teloxide::adaptors::Throttle;
use teloxide::dispatching::Dispatcher;
use teloxide::dptree;
use teloxide::error_handlers::ErrorHandler;
use teloxide::stop::StopToken;
use teloxide::types::{AllowedUpdate, Update};
use teloxide::update_listeners::{AsUpdateStream, Polling, UpdateListener};
use teloxide::{Bot, RequestError};
use thiserror::Error;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::cli::{Exit, RunArgs};
use crate::clock::SystemClock;
use crate::config::{Config, ConfigError, EnvSnapshot};
use crate::handlers::{self, Deps, HandlerError};
use crate::logging::{self, LoggingError};
use crate::ops::backup;
use crate::ops::retention::{Maintenance, MaintenanceSettings};
use crate::schedule::engine::{Engine, EngineError};
use crate::storage::sqlite::{OpenMode, SqliteStorage};
use crate::storage::{Integrity, Storage, StorageError};
use crate::telegram::{self, SharedTelegram, TeloxideApi};

/// Time the dispatcher gets to finish running handlers after a signal.
const DRAIN_BUDGET: Duration = Duration::from_secs(6);

/// Time the connection pool gets to close after the dispatcher stopped.
const POOL_CLOSE_BUDGET: Duration = Duration::from_secs(1);

/// Time the runtime gets to stop leftover tasks after `run` returned.
const RUNTIME_SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// Long-polling timeout of `getUpdates`; must stay below teloxide's 17 s
/// HTTP timeout.
const POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// Error of `birthday_bot run`; printed to stderr, so it never holds
/// personal data or the token.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RunError {
    /// Config cannot be loaded, is invalid or lacks the token.
    #[error(transparent)]
    Config(ConfigError),
    /// Logging cannot be initialized.
    #[error("не удалось настроить логирование: {0}")]
    Logging(#[source] LoggingError),
    /// Tokio runtime cannot be created.
    #[error("не удалось запустить runtime")]
    Runtime(#[source] io::Error),
    /// Signal handlers cannot be installed.
    #[error("не удалось установить обработчики сигналов")]
    Signals(#[source] io::Error),
    /// Database file is missing and `--init` was not given.
    #[error(
        "файл БД не найден: {}; создайте его командой `birthday_bot migrate` или запустите `run --init`",
        path.display()
    )]
    DatabaseMissing {
        /// Configured path.
        path: std::path::PathBuf,
    },
    /// A database with a schema has pending migrations; `migrate` applies
    /// them after a snapshot.
    #[error("в БД есть непримененные миграции ({count}); выполните `birthday_bot migrate`")]
    MigrationsPending {
        /// Number of pending migrations.
        count: usize,
    },
    /// Integrity check failed.
    #[error("БД повреждена: PRAGMA quick_check не прошла")]
    IntegrityCheckFailed,
    /// Opening, checking or migrating the database failed.
    #[error("ошибка БД: {0}")]
    Storage(#[source] StorageError),
    /// HTTP client cannot be built.
    #[error("не удалось создать HTTP-клиент Bot API")]
    HttpClient(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Token rejected (401).
    #[error("Bot API отклонил токен (401 Unauthorized)")]
    InvalidToken,
    /// Another instance polls with the same token (409).
    #[error(
        "другой экземпляр бота уже получает обновления с этим токеном (409 Conflict); запущен только один экземпляр"
    )]
    Conflict,
    /// `getMe` at start failed.
    #[error("не удалось подключиться к Bot API: {code}")]
    Startup {
        /// Classified error code.
        code: &'static str,
    },
    /// Handlers or the scheduler did not finish within the shutdown budget.
    #[error(
        "обработчики или текущая рассылка планировщика не завершились за отведённое время остановки; незавершённая доставка будет повторена после перезапуска"
    )]
    ShutdownTimeout,
    /// Another `run` holds this database's instance lock; a second scheduler
    /// would resend deliveries in flight.
    #[error(
        "другой экземпляр бота уже работает с этой БД (занята блокировка {}); запущен только один экземпляр",
        path.display()
    )]
    AlreadyRunning {
        /// Lock file path.
        path: std::path::PathBuf,
    },
    /// Instance lock file cannot be opened or locked.
    #[error("не удалось взять блокировку экземпляра {}", path.display())]
    InstanceLock {
        /// Lock file path.
        path: std::path::PathBuf,
        /// I/O error.
        #[source]
        source: io::Error,
    },
    /// Scheduler failed at start (`recover` could not write the database).
    #[error("планировщик напоминаний остановился с ошибкой: {}", .0.code())]
    Scheduler(#[source] EngineError),
    /// Scheduler panicked outside its per-chat guard.
    #[error("планировщик напоминаний аварийно остановился")]
    SchedulerPanic,
}

impl RunError {
    /// [`Exit::DatabaseNotReady`] for a missing or unmigrated database,
    /// [`Exit::Failure`] otherwise.
    pub const fn exit(&self) -> Exit {
        match self {
            Self::DatabaseMissing { .. } | Self::MigrationsPending { .. } => Exit::DatabaseNotReady,
            _ => Exit::Failure,
        }
    }

    /// Maps a missing database file to [`RunError::DatabaseMissing`].
    fn from_storage(error: StorageError) -> Self {
        match error {
            StorageError::DatabaseMissing { path } => Self::DatabaseMissing { path },
            other => Self::Storage(other),
        }
    }
}

/// Signal that requested the shutdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSignal {
    /// SIGINT.
    Interrupt,
    /// SIGTERM (`docker stop`, `systemctl stop`).
    Terminate,
    /// A background task failed fatally; not a real signal.
    Fatal,
}

impl ShutdownSignal {
    /// Name for the `signal` log field.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interrupt => "sigint",
            Self::Terminate => "sigterm",
            Self::Fatal => "fatal",
        }
    }
}

/// Installed SIGINT and SIGTERM handlers.
///
/// Register them before the long start-up steps: from then on the signals
/// no longer kill the process.
#[derive(Debug)]
pub struct Signals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl Signals {
    /// Installs the handlers; must be called inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The I/O error of the signal registration.
    pub fn register() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Waits for the first SIGINT or SIGTERM.
    pub async fn recv(mut self) -> ShutdownSignal {
        #[cfg(unix)]
        {
            tokio::select! {
                Some(()) = self.interrupt.recv() => ShutdownSignal::Interrupt,
                Some(()) = self.terminate.recv() => ShutdownSignal::Terminate,
                else => std::future::pending().await,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &mut self;
            match tokio::signal::ctrl_c().await {
                Ok(()) => ShutdownSignal::Interrupt,
                Err(_) => std::future::pending().await,
            }
        }
    }
}

/// Parameters of [`serve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServeOptions {
    /// Long-polling timeout of `getUpdates`.
    pub poll_timeout: Duration,
    /// Time running handlers get after a shutdown signal.
    pub drain_budget: Duration,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            poll_timeout: POLL_TIMEOUT,
            drain_budget: DRAIN_BUDGET,
        }
    }
}

/// How [`serve`] ended without an error.
#[derive(Clone, PartialEq, Eq)]
struct ServeOutcome {
    /// Signal that stopped the dispatcher; `None` if the listener ended.
    pub signal: Option<ShutdownSignal>,
    /// `allowed_updates` derived from the handler tree, as Bot API names.
    pub allowed_updates: Vec<String>,
}

impl std::fmt::Debug for ServeOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOutcome")
            .field("signal", &self.signal)
            .field("allowed_updates_len", &self.allowed_updates.len())
            .finish()
    }
}

/// Runs `birthday_bot run` to completion on its own runtime; call it
/// outside any runtime.
///
/// # Errors
///
/// Any [`RunError`].
pub fn run(config_path: Option<&Path>, args: &RunArgs) -> Result<(), RunError> {
    let env = EnvSnapshot::from_process();
    let config = Config::load(config_path, &env).map_err(RunError::Config)?;
    logging::init(&config.logging.settings()).map_err(RunError::Logging)?;
    install_panic_hook();
    let token = config.bot_token(&env).map_err(RunError::Config)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(RunError::Runtime)?;
    let result = runtime.block_on(run_bot(&config, token, args.init));
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_GRACE);
    match &result {
        Ok(()) => tracing::info!(event = "bot_stopped", "bot stopped"),
        Err(error) => tracing::error!(
            event = "bot_failed",
            exit_code = error.exit().code(),
            "bot stopped with an error"
        ),
    }
    result
}

/// Logs only the panic location: the default hook prints the message,
/// which may contain personal data.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let (file, line) = info.location().map_or(("unknown", 0), |location| {
            (location.file(), location.line())
        });
        tracing::error!(event = "panic", file, line, "panic");
    }));
}

async fn run_bot(config: &Config, token: SecretString, init: bool) -> Result<(), RunError> {
    let signals = Signals::register().map_err(RunError::Signals)?;
    tracing::info!(event = "bot_starting", "starting");
    let clock = SystemClock::shared();
    let db = open_database(&config.database.path, init).await?;
    // Taken before any background service or Bot API call and held until
    // the pool is closed, so a second `run` cannot resend a delivery.
    let lock = match InstanceLock::acquire(&config.database.path) {
        Ok(lock) => lock,
        Err(error) => {
            db.close().await;
            return Err(error);
        }
    };
    let bot = match build_bot(&token) {
        Ok(bot) => bot,
        Err(error) => {
            db.close().await;
            drop(lock);
            return Err(error);
        }
    };
    drop(token);
    let telegram: SharedTelegram = Arc::new(TeloxideApi::new(bot.clone()));
    drop(spawn_command_menus(telegram.clone(), config));
    let deps = Deps::new(telegram, db, clock, config.defaults.language).with_config(config);
    let (deps, background) = Background::start(deps, config);
    let result = serve_and_close(
        bot,
        deps,
        handlers::schema::<SqliteStorage>(),
        background,
        signals.recv(),
        ServeOptions::default(),
    )
    .await;
    drop(lock);
    result
}

/// Exclusive advisory lock `<db>.lock` of one `run` per database, released
/// on drop or process exit. `birthday_bot backup` does not take it.
#[derive(Debug)]
pub struct InstanceLock {
    _file: std::fs::File,
}

impl InstanceLock {
    /// Lock file path for the database at `db_path`.
    pub fn path_for(db_path: &Path) -> std::path::PathBuf {
        let mut name = db_path.as_os_str().to_owned();
        name.push(".lock");
        std::path::PathBuf::from(name)
    }

    /// Takes the lock without waiting.
    ///
    /// # Errors
    ///
    /// [`RunError::AlreadyRunning`] when it is held elsewhere,
    /// [`RunError::InstanceLock`] on I/O errors.
    pub fn acquire(db_path: &Path) -> Result<Self, RunError> {
        let path = Self::path_for(db_path);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(source) => return Err(RunError::InstanceLock { path, source }),
        };
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                tracing::error!(event = "instance_lock_busy", "another instance is running");
                Err(RunError::AlreadyRunning { path })
            }
            Err(std::fs::TryLockError::Error(source)) => {
                Err(RunError::InstanceLock { path, source })
            }
        }
    }
}

/// Runs [`serve_with_background`], then always closes the pool within
/// [`POOL_CLOSE_BUDGET`]; closing the last connection checkpoints the WAL.
async fn serve_and_close<S: Storage, F>(
    bot: Throttle<Bot>,
    deps: Deps<S>,
    handler: teloxide::dispatching::UpdateHandler<HandlerError>,
    background: Background<S>,
    shutdown: F,
    options: ServeOptions,
) -> Result<(), RunError>
where
    F: Future<Output = ShutdownSignal> + Send + 'static,
{
    let db = deps.db.clone();
    let served = serve_with_background(bot, deps, handler, background, shutdown, options).await;
    if tokio::time::timeout(POOL_CLOSE_BUDGET, db.close())
        .await
        .is_err()
    {
        tracing::warn!(
            event = "db_close_timeout",
            "database pool did not close in time"
        );
    }
    served.map(|_| ())
}

/// Opens the database for `run`.
///
/// A missing file is created only with `init`. Migrations are applied only
/// to a database without any schema; a populated one must go through
/// `birthday_bot migrate`, which takes a snapshot first.
///
/// # Errors
///
/// [`RunError::DatabaseMissing`], [`RunError::MigrationsPending`],
/// [`RunError::IntegrityCheckFailed`] or [`RunError::Storage`].
async fn open_database(path: &Path, init: bool) -> Result<SqliteStorage, RunError> {
    let mode = if init {
        OpenMode::CreateIfMissing
    } else {
        OpenMode::Existing
    };
    let db = SqliteStorage::open(path, mode)
        .await
        .map_err(RunError::from_storage)?;
    if let Err(error) = prepare_database(&db).await {
        db.close().await;
        return Err(error);
    }
    Ok(db)
}

async fn prepare_database<S: Storage>(db: &S) -> Result<(), RunError> {
    let integrity = db.check_integrity().await.map_err(RunError::Storage)?;
    if let Integrity::Damaged { problems } = integrity {
        tracing::error!(
            event = "db_quick_check_failed",
            count = problems,
            "database integrity check failed"
        );
        return Err(RunError::IntegrityCheckFailed);
    }
    let pending = db
        .pending_migrations()
        .await
        .map_err(RunError::from_storage)?;
    if pending.is_empty() {
        return Ok(());
    }
    let is_empty = db.is_empty().await.map_err(RunError::from_storage)?;
    if !is_empty {
        tracing::error!(
            event = "db_migrations_pending",
            count = pending.len(),
            "run `birthday_bot migrate` first"
        );
        return Err(RunError::MigrationsPending {
            count: pending.len(),
        });
    }
    db.migrate().await.map_err(RunError::from_storage)?;
    tracing::info!(
        event = "db_migrations_applied",
        count = pending.len(),
        "migrations applied to a new database"
    );
    Ok(())
}

// ---- Background services ----

/// Background services of `run` that live next to the dispatcher.
#[derive(Debug)]
struct Background<S> {
    /// Scheduler engine; started once `getMe` succeeded.
    pub engine: Engine<S>,
    /// Retention, daily backup and maintainer alerts; started at once.
    pub maintenance: Maintenance<S>,
    /// Backup directory owner, awaited after every handle is gone so a
    /// snapshot in progress can finish; `None` when there is no owner.
    pub backup_owner: Option<JoinHandle<()>>,
}

impl<S: Storage> Background<S> {
    /// Spawns the backup owner and builds the engine and the maintenance
    /// task; must be called inside a Tokio runtime.
    ///
    /// Returns `deps` with the backup handle set; the engine shares them, and
    /// so the role cache and `/status` counters, with the handlers.
    pub fn start(deps: Deps<S>, config: &Config) -> (Deps<S>, Self) {
        let (handle, backup_owner) =
            backup::spawn_owner(deps.db.clone(), config.backup.clone(), deps.clock.clone());
        let deps = deps.with_backup(handle.clone());
        let engine = Engine::new(deps.clone(), &config.scheduler);
        let settings = MaintenanceSettings {
            retention: config.retention.clone(),
            daily_backup_at_utc: config.backup.daily_at_utc,
            maintainers: config.maintainers.ids().to_vec(),
            started_at: deps.maintainer.metrics.started_at(),
            tick: Duration::from_secs(u64::from(config.scheduler.tick_seconds.max(1))),
        };
        let maintenance = Maintenance::new(
            deps.db.clone(),
            deps.clock.clone(),
            deps.telegram.clone(),
            Some(handle),
            settings,
        )
        .with_rate_limit(deps.rate_limit.clone());
        (
            deps,
            Self {
                engine,
                maintenance,
                backup_owner: Some(backup_owner),
            },
        )
    }
}

/// Moment the shared shutdown was requested; `None` while running.
type StopSender = Arc<watch::Sender<Option<Instant>>>;

/// Records the shutdown request (once) and returns its moment.
fn request_stop(stop: &StopSender) -> Instant {
    let mut at = Instant::now();
    stop.send_if_modified(|value| match value {
        Some(earlier) => {
            at = *earlier;
            false
        }
        None => {
            *value = Some(at);
            true
        }
    });
    at
}

async fn wait_for_stop(mut stop: watch::Receiver<Option<Instant>>) {
    // An error means the sender is dropped: nothing can run any more.
    let _ = stop.wait_for(Option::is_some).await;
}

/// Engine task: waits for a successful `getMe`, then runs the engine. A
/// start failure or panic is reported through `fatal`.
async fn run_engine<S: Storage>(
    engine: Engine<S>,
    started: oneshot::Receiver<()>,
    stop: watch::Receiver<Option<Instant>>,
    fatal: oneshot::Sender<()>,
) -> Result<(), RunError> {
    tokio::select! {
        biased;
        () = wait_for_stop(stop.clone()) => return Ok(()),
        started = started => {
            if started.is_err() {
                return Ok(());
            }
        }
    }
    match AssertUnwindSafe(engine.run(wait_for_stop(stop)))
        .catch_unwind()
        .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            tracing::error!(
                event = "scheduler_failed",
                error_code = error.code(),
                "scheduler failed at start; stopping"
            );
            let _ = fatal.send(());
            Err(RunError::Scheduler(error))
        }
        Err(_payload) => {
            // The payload is dropped unread: it may contain personal data.
            tracing::error!(event = "scheduler_panic", "scheduler panicked; stopping");
            let _ = fatal.send(());
            Err(RunError::SchedulerPanic)
        }
    }
}

/// Waits for `task` until `deadline`, then aborts it; `None` on timeout.
async fn join_until<T>(
    task: &mut JoinHandle<T>,
    deadline: Instant,
) -> Option<Result<T, tokio::task::JoinError>> {
    match tokio::time::timeout_at(deadline, &mut *task).await {
        Ok(joined) => Some(joined),
        Err(_) => {
            task.abort();
            None
        }
    }
}

/// Runs the dispatcher and the background services under one shared
/// shutdown; background tasks get the handlers' deadline.
///
/// # Errors
///
/// The error of [`serve`] first; then [`RunError::Scheduler`],
/// [`RunError::SchedulerPanic`] or [`RunError::ShutdownTimeout`].
async fn serve_with_background<S: Storage, F>(
    bot: Throttle<Bot>,
    deps: Deps<S>,
    handler: teloxide::dispatching::UpdateHandler<HandlerError>,
    background: Background<S>,
    shutdown: F,
    options: ServeOptions,
) -> Result<ServeOutcome, RunError>
where
    F: Future<Output = ShutdownSignal> + Send + 'static,
{
    let Background {
        engine,
        maintenance,
        backup_owner,
    } = background;
    let (stop_tx, stop_rx) = watch::channel(None::<Instant>);
    let stop_tx: StopSender = Arc::new(stop_tx);
    let (fatal_tx, fatal_rx) = oneshot::channel::<()>();
    let (started_tx, started_rx) = oneshot::channel::<()>();

    let mut maintenance_task = tokio::spawn(maintenance.run(wait_for_stop(stop_rx.clone())));
    let mut engine_task = tokio::spawn(run_engine(engine, started_rx, stop_rx, fatal_tx));

    let relay = stop_tx.clone();
    let shared_shutdown = async move {
        let signal = tokio::select! {
            signal = shutdown => signal,
            Ok(()) = fatal_rx => ShutdownSignal::Fatal,
        };
        request_stop(&relay);
        signal
    };
    let served = serve(
        bot,
        deps,
        handler,
        shared_shutdown,
        options,
        Some(started_tx),
    )
    .await;
    let deadline = request_stop(&stop_tx) + options.drain_budget;

    let engine_result = match join_until(&mut engine_task, deadline).await {
        Some(Ok(result)) => result,
        Some(Err(_join_error)) => {
            tracing::error!(event = "scheduler_panic", "scheduler task ended abnormally");
            Err(RunError::SchedulerPanic)
        }
        None => {
            tracing::error!(
                event = "scheduler_shutdown_timeout",
                "scheduler tick did not finish in time"
            );
            Err(RunError::ShutdownTimeout)
        }
    };
    match join_until(&mut maintenance_task, deadline).await {
        Some(Ok(())) => {}
        Some(Err(_join_error)) => {
            // The payload is not logged: it may contain personal data.
            tracing::error!(
                event = "maintenance_panic",
                "maintenance task ended abnormally"
            );
        }
        None => tracing::warn!(
            event = "maintenance_shutdown_timeout",
            "maintenance task did not stop in time"
        ),
    }
    if let Some(mut owner) = backup_owner {
        match join_until(&mut owner, deadline).await {
            Some(Ok(())) => {}
            Some(Err(_join_error)) => {
                tracing::error!(
                    event = "backup_owner_panic",
                    "backup owner ended abnormally"
                );
            }
            None => tracing::warn!(
                event = "backup_shutdown_timeout",
                "snapshot in progress abandoned at shutdown"
            ),
        }
    }
    let outcome = served?;
    engine_result?;
    Ok(outcome)
}

/// Registers the command menus in the background, so a slow or failing
/// Bot API neither delays the start nor stops the bot.
fn spawn_command_menus(telegram: SharedTelegram, config: &Config) -> JoinHandle<()> {
    let maintainers = config.maintainers.ids().to_vec();
    let lang = config.defaults.language;
    tokio::spawn(async move {
        telegram::commands::register_menus(telegram.as_ref(), &maintainers, lang).await;
    })
}

/// Builds the throttled bot; must be called inside a Tokio runtime.
///
/// # Errors
///
/// [`RunError::HttpClient`] where `Bot::new` would panic.
fn build_bot(token: &SecretString) -> Result<Throttle<Bot>, RunError> {
    let client = teloxide::net::default_reqwest_settings()
        .build()
        .map_err(|error| RunError::HttpClient(Box::new(error)))?;
    let bot = Bot::with_client(token.expose_secret(), client);
    Ok(Throttle::new_spawn(bot, Limits::default()))
}

/// Runs the long-polling dispatcher until `shutdown` resolves or the
/// listener fails fatally. `started` fires once `getMe` succeeded.
///
/// # Errors
///
/// [`RunError::Conflict`] on 409, [`RunError::InvalidToken`] on 401,
/// [`RunError::Startup`] when `getMe` fails, [`RunError::ShutdownTimeout`]
/// when handlers miss the drain budget.
async fn serve<S: Storage, F>(
    bot: Throttle<Bot>,
    deps: Deps<S>,
    handler: teloxide::dispatching::UpdateHandler<HandlerError>,
    shutdown: F,
    options: ServeOptions,
    started: Option<oneshot::Sender<()>>,
) -> Result<ServeOutcome, RunError>
where
    F: Future<Output = ShutdownSignal> + Send + 'static,
{
    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![deps])
        .default_handler(|update: Arc<Update>| async move {
            tracing::debug!(
                event = "update_unhandled",
                update_kind = handlers::update_kind_name(&update),
                "update not handled"
            );
        })
        .error_handler(Arc::new(
            |error: HandlerError| async move { match error {} },
        ))
        .build();

    // Handle the signal even while start-up requests hang (each up to 17 s).
    let mut shutdown = Box::pin(shutdown);
    let builder = Polling::builder(bot).timeout(options.poll_timeout);
    let polling = tokio::select! {
        builder = builder.delete_webhook() => builder.build(),
        signal = &mut shutdown => {
            tracing::info!(event = "shutdown_requested",
                signal = signal.as_str(),
                "stopping before polling started"
            );
            return Ok(ServeOutcome { signal: Some(signal), allowed_updates: Vec::new() });
        }
    };
    let mut listener = HintLogger::new(polling, started);
    let stop = listener.stop_token();
    let listener_errors = Arc::new(ListenerErrors {
        stop: stop.clone(),
        fatal: Mutex::new(None),
    });

    let (signal_tx, signal_rx) = watch::channel(None::<(ShutdownSignal, Instant)>);
    let watcher = tokio::spawn(async move {
        let signal = shutdown.await;
        tracing::info!(
            event = "shutdown_requested",
            signal = signal.as_str(),
            "stopping"
        );
        stop.stop();
        signal_tx.send_replace(Some((signal, Instant::now())));
    });

    let allowed_updates = listener.allowed_updates.clone();
    let drain_budget = options.drain_budget;
    let mut deadline_rx = signal_rx.clone();
    let deadline = async move {
        let at = match deadline_rx.wait_for(Option::is_some).await {
            Ok(value) => value.map(|(_, at)| at),
            Err(_) => None,
        };
        match at {
            Some(at) => tokio::time::sleep_until(at + drain_budget).await,
            None => std::future::pending().await,
        }
    };

    tracing::info!(event = "bot_started", "polling for updates");
    let dispatched = tokio::select! {
        result = dispatcher.try_dispatch_with_listener(listener, listener_errors.clone()) => result,
        () = deadline => {
            watcher.abort();
            tracing::error!(event = "shutdown_timeout", "handlers did not finish in time");
            return Err(RunError::ShutdownTimeout);
        }
    };
    watcher.abort();

    let signal = *signal_rx.borrow();
    if let Some((_, at)) = signal {
        tracing::info!(
            event = "shutdown_done",
            duration_ms = u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX),
            "dispatcher stopped"
        );
    }
    if let Err(error) = dispatched {
        let error = telegram::errors::classify(&error);
        tracing::error!(
            event = "bot_start_failed",
            error_code = error.code(),
            "getMe failed"
        );
        return Err(if error.is_invalid_token() {
            RunError::InvalidToken
        } else {
            RunError::Startup { code: error.code() }
        });
    }
    if let Some(fatal) = listener_errors.take_fatal() {
        return Err(fatal);
    }
    let allowed_updates = allowed_updates
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    Ok(ServeOutcome {
        signal: signal.map(|(signal, _)| signal),
        allowed_updates,
    })
}

/// Logs listener errors by code only; stops on 409 and 401, which retrying
/// cannot fix.
struct ListenerErrors {
    stop: StopToken,
    fatal: Mutex<Option<RunError>>,
}

impl ListenerErrors {
    fn take_fatal(&self) -> Option<RunError> {
        self.fatal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl ErrorHandler<RequestError> for ListenerErrors {
    fn handle_error(self: Arc<Self>, error: RequestError) -> BoxFuture<'static, ()> {
        let error = telegram::errors::classify(&error);
        let fatal = if error.is_conflict() {
            tracing::error!(
                event = "update_conflict",
                error_code = error.code(),
                "another instance polls with the same token (409 Conflict); exiting"
            );
            Some(RunError::Conflict)
        } else if error.is_invalid_token() {
            tracing::error!(
                event = "update_listener_failed",
                error_code = error.code(),
                "token rejected; exiting"
            );
            Some(RunError::InvalidToken)
        } else {
            tracing::warn!(
                event = "update_listener_error",
                error_code = error.code(),
                "getUpdates failed, retrying"
            );
            None
        };
        if let Some(fatal) = fatal {
            let mut slot = self.fatal.lock().unwrap_or_else(PoisonError::into_inner);
            if slot.is_none() {
                *slot = Some(fatal);
            }
            self.stop.stop();
        }
        Box::pin(async {})
    }
}

/// Logs the `allowed_updates` teloxide derives (it logs them only through
/// `log`) and fires `started`, since the hint follows a successful `getMe`.
struct HintLogger<L> {
    inner: L,
    allowed_updates: Arc<Mutex<Vec<String>>>,
    started: Option<oneshot::Sender<()>>,
}

impl<L> HintLogger<L> {
    fn new(inner: L, started: Option<oneshot::Sender<()>>) -> Self {
        Self {
            inner,
            allowed_updates: Arc::new(Mutex::new(Vec::new())),
            started,
        }
    }
}

fn allowed_update_name(update: AllowedUpdate) -> String {
    match serde_json::to_value(update) {
        Ok(serde_json::Value::String(name)) => name,
        _ => "unknown".to_owned(),
    }
}

impl<L: UpdateListener> UpdateListener for HintLogger<L> {
    type Err = L::Err;

    fn stop_token(&mut self) -> StopToken {
        self.inner.stop_token()
    }

    fn hint_allowed_updates(&mut self, hint: &mut dyn Iterator<Item = AllowedUpdate>) {
        let hint: Vec<AllowedUpdate> = hint.collect();
        let mut names: Vec<String> = hint.iter().copied().map(allowed_update_name).collect();
        names.sort();
        tracing::info!(event = "allowed_updates",
            updates = %names.join(","),
            "allowed updates"
        );
        *self
            .allowed_updates
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = names;
        self.inner.hint_allowed_updates(&mut hint.into_iter());
        if let Some(started) = self.started.take() {
            let _ = started.send(());
        }
    }
}

impl<'a, L: AsUpdateStream<'a>> AsUpdateStream<'a> for HintLogger<L> {
    type StreamErr = L::StreamErr;
    type Stream = L::Stream;

    fn as_stream(&'a mut self) -> Self::Stream {
        self.inner.as_stream()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, VecDeque};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use teloxide::dispatching::{UpdateFilterExt, UpdateHandler};
    use teloxide::types::{ChatId, Message};
    use teloxide::ApiError as TgApiError;
    use tokio::sync::{oneshot, Notify};
    use tracing::Level;

    use chrono::{DateTime, NaiveDate, TimeZone, Utc};
    use teloxide::types::{
        BotCommand, BotCommandScope, CallbackQueryId, FileId, MessageId, UserId,
    };

    use super::*;
    use crate::clock::FakeClock;
    use crate::domain::{BirthdaySource, DayMonth, PersonName};
    use crate::error::AppError;
    use crate::i18n::{self, Key, Lang};
    use crate::logging::{LogCapture, LogFormat};
    use crate::storage::birthdays::NewBirthday;
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::deliveries;
    use crate::storage::dialogs::DialogRow;
    use crate::storage::meta::MetaKey;
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::{
        unix_ts, BirthdayRepository, ChatRepository, DeliveryRepository, DialogRepository,
        MetaRepository, Transaction,
    };
    use crate::telegram::{
        api::ApiFuture, api::FileInfo, FakeTelegram, Html, InlineKeyboard, MemberStatus,
        SendOptions, TelegramApi,
    };

    /// Shutdown budget of `run`: all three budgets plus a margin for logs.
    const SHUTDOWN_BUDGET: Duration = Duration::from_secs(8);

    const TOKEN: &str = "123456:TEST-token";
    const SECRET_TEXT: &str = "Zyxwvut Qponml 31.12";

    // ---- Minimal mock of the Bot API (plain HTTP on 127.0.0.1) ----

    #[derive(Default)]
    struct MockState {
        updates: VecDeque<serde_json::Value>,
        conflict: bool,
        unauthorized: bool,
        webhook_info_delay: Duration,
        methods: Vec<String>,
    }

    struct MockApi {
        url: String,
        state: Arc<Mutex<MockState>>,
        stop: Arc<AtomicBool>,
    }

    impl MockApi {
        fn start(state: MockState) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let state = Arc::new(Mutex::new(state));
            let stop = Arc::new(AtomicBool::new(false));
            let (st, sp) = (state.clone(), stop.clone());
            thread::spawn(move || {
                while !sp.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let st = st.clone();
                            thread::spawn(move || handle(stream, &st));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self { url, state, stop }
        }

        fn methods(&self) -> Vec<String> {
            self.state.lock().unwrap().methods.clone()
        }

        fn bot(&self) -> Throttle<Bot> {
            let client = teloxide::net::default_reqwest_settings()
                .no_proxy()
                .build()
                .unwrap();
            let bot = Bot::with_client(TOKEN, client).set_api_url(self.url.parse().unwrap());
            Throttle::new_spawn(bot, Limits::default())
        }
    }

    impl Drop for MockApi {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn handle(mut stream: TcpStream, state: &Mutex<MockState>) {
        stream.set_nonblocking(false).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let length = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while buf.len() < header_end + length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let path = head.split_whitespace().nth(1).unwrap_or("").to_owned();
        // teloxide names methods after its payloads (`GetMe`); the Bot API
        // treats method names case-insensitively.
        let method = path.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let (status, body, delay) = respond(&method, state);
        thread::sleep(delay);
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes());
    }

    fn respond(method: &str, state: &Mutex<MockState>) -> (&'static str, String, Duration) {
        let mut st = state.lock().unwrap();
        st.methods.push(method.to_owned());
        let none = Duration::ZERO;
        match method {
            "getme" if st.unauthorized => (
                "401 Unauthorized",
                testdata!("app/get_me_unauthorized.json").to_owned(),
                none,
            ),
            "getme" => ("200 OK", testdata!("app/get_me.json").to_owned(), none),
            "getwebhookinfo" => (
                "200 OK",
                testdata!("app/get_webhook_info.json").to_owned(),
                st.webhook_info_delay,
            ),
            "getupdates" if st.conflict => (
                "409 Conflict",
                testdata!("app/get_updates_conflict.json").to_owned(),
                none,
            ),
            "getupdates" => match st.updates.pop_front() {
                Some(update) => {
                    let mut body = fixture_value(testdata!("app/get_updates_empty.json"));
                    body["result"] = serde_json::Value::Array(vec![update]);
                    ("200 OK", body.to_string(), none)
                }
                None => (
                    "200 OK",
                    testdata!("app/get_updates_empty.json").to_owned(),
                    Duration::from_millis(50),
                ),
            },
            _ => ("200 OK", testdata!("app/ok_true.json").to_owned(), none),
        }
    }

    // ---- Helpers ----

    fn fixture_value(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    fn message(update_id: u32, chat: i64, text: &str) -> serde_json::Value {
        let mut update = fixture_value(testdata!("app/private_text_update.json"));
        update["update_id"] = update_id.into();
        let message = &mut update["message"];
        message["message_id"] = update_id.into();
        message["chat"]["id"] = chat.into();
        message["from"]["id"] = chat.into();
        message["text"] = text.into();
        update
    }

    async fn deps(fake: &Arc<FakeTelegram>) -> Deps<SqliteStorage> {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let telegram: SharedTelegram = fake.clone();
        Deps::new(telegram, db, Arc::new(FakeClock::new(Utc::now())), Lang::Ru)
    }

    fn options(drain: Duration) -> ServeOptions {
        ServeOptions {
            poll_timeout: Duration::from_secs(1),
            drain_budget: drain,
        }
    }

    fn manual_shutdown() -> (
        oneshot::Sender<()>,
        impl Future<Output = ShutdownSignal> + Send,
    ) {
        let (tx, rx) = oneshot::channel::<()>();
        let fut = async move {
            match rx.await {
                Ok(()) => ShutdownSignal::Terminate,
                Err(_) => std::future::pending().await,
            }
        };
        (tx, fut)
    }

    async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(10), "timeout: {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // ---- Helpers of the background services ----

    fn background_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 14, 12, 0, 0).unwrap()
    }

    const REMINDER_CHAT: i64 = 4242;

    const MAINTAINER: i64 = 77;

    fn snapshot_names(dir: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(backup::SNAPSHOT_PREFIX))
            .collect();
        names.sort();
        names
    }

    /// Config with [`MAINTAINER`], snapshots in `dir/backups` and `extra` TOML.
    fn test_config(dir: &Path, extra: &str) -> Config {
        let text = format!(
            "maintainers = [{MAINTAINER}]\n[backup]\ndir = {:?}\n{extra}",
            dir.join("backups").display().to_string()
        );
        let env = EnvSnapshot::from_pairs([("BIRTHDAY_BOT_TOKEN", "1:x")]);
        Config::parse(&text, &env).unwrap()
    }

    /// Deps on a migrated file database at [`background_now`].
    ///
    /// Not in-memory: sqlx drops a connection cancelled mid-query, and a
    /// single-connection in-memory pool would reopen an empty database.
    async fn background_deps(telegram: SharedTelegram, config: &Config) -> Deps<SqliteStorage> {
        let dir = config.backup.dir.parent().unwrap();
        let db = SqliteStorage::open(&dir.join("bg.sqlite"), OpenMode::CreateIfMissing)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        Deps::new(
            telegram,
            db,
            Arc::new(FakeClock::new(background_now())),
            Lang::Ru,
        )
        .with_config(config)
    }

    async fn meta_value(db: &SqliteStorage, key: MetaKey) -> Option<String> {
        let mut conn = db.session().await.unwrap();
        conn.get_meta(key).await.unwrap()
    }

    /// Active group [`REMINDER_CHAT`] with one record due at [`background_now`].
    async fn seed_due_reminder(db: &SqliteStorage) {
        let setup = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            REMINDER_CHAT,
            ChatKind::Group,
            Some("ru"),
            &ChatDefaults::default(),
            setup,
        )
        .await
        .unwrap();
        tx.set_chat_notifications_enabled(REMINDER_CHAT, true, setup)
            .await
            .unwrap();
        tx.set_chat_timezone(REMINDER_CHAT, chrono_tz::UTC, setup)
            .await
            .unwrap();
        tx.set_chat_notify_minute(REMINDER_CHAT, 0, setup)
            .await
            .unwrap();
        tx.set_chat_last_processed_date(
            REMINDER_CHAT,
            NaiveDate::from_ymd_opt(2026, 3, 13).unwrap(),
        )
        .await
        .unwrap();
        let record = NewBirthday {
            name: PersonName::from_stored("Qwzxv Jkplm".to_owned()),
            day_month: Some(DayMonth::new(14, 3).unwrap()),
            year: None,
            username: None,
            notes: None,
            source: BirthdaySource::Input,
            review_reason: None,
            warnings: Vec::new(),
            date_set_at: unix_ts(setup),
            created_by: None,
        };
        tx.insert_birthday(REMINDER_CHAT, &record, setup)
            .await
            .unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    async fn seed_expired_dialog(db: &SqliteStorage) {
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            REMINDER_CHAT,
            ChatKind::Group,
            Some("ru"),
            &ChatDefaults::default(),
            background_now(),
        )
        .await
        .unwrap();
        let row = DialogRow {
            chat_id: REMINDER_CHAT,
            user_id: 918_273_645,
            kind: "add".to_owned(),
            step: "name".to_owned(),
            payload: "{}".to_owned(),
            nonce: "ABCDEFGH".to_owned(),
            prompt_message_id: None,
            expires_at: unix_ts(background_now()) - 60,
        };
        tx.upsert_dialog(&row).await.unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    async fn dialog_count(db: &SqliteStorage) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM dialogs")
            .fetch_one(db.pool())
            .await
            .unwrap()
    }

    async fn delivery_statuses(db: &SqliteStorage) -> Vec<String> {
        sqlx::query_scalar("SELECT status FROM deliveries ORDER BY id")
            .fetch_all(db.pool())
            .await
            .unwrap()
    }

    /// FakeTelegram whose send to [`REMINDER_CHAT`] signals `started` and then
    /// waits `wait`.
    #[derive(Debug)]
    struct SlowSend {
        inner: Arc<FakeTelegram>,
        started: Arc<Notify>,
        wait: Duration,
    }

    impl TelegramApi for SlowSend {
        fn send_text<'a>(
            &'a self,
            chat: ChatId,
            text: &'a Html,
            options: SendOptions,
        ) -> ApiFuture<'a, MessageId> {
            if chat != ChatId(REMINDER_CHAT) {
                return self.inner.send_text(chat, text, options);
            }
            let started = self.started.clone();
            let wait = self.wait;
            Box::pin(async move {
                started.notify_one();
                tokio::time::sleep(wait).await;
                self.inner.send_text(chat, text, options).await
            })
        }
        fn edit_text<'a>(
            &'a self,
            chat: ChatId,
            message: MessageId,
            text: &'a Html,
            keyboard: Option<InlineKeyboard>,
        ) -> ApiFuture<'a, ()> {
            self.inner.edit_text(chat, message, text, keyboard)
        }
        fn answer_callback<'a>(
            &'a self,
            query: &'a CallbackQueryId,
            text: Option<&'a str>,
            alert: bool,
        ) -> ApiFuture<'a, ()> {
            self.inner.answer_callback(query, text, alert)
        }
        fn get_chat_member(&self, chat: ChatId, user: UserId) -> ApiFuture<'_, MemberStatus> {
            self.inner.get_chat_member(chat, user)
        }
        fn send_document<'a>(
            &'a self,
            chat: ChatId,
            file_name: &'a str,
            bytes: Vec<u8>,
        ) -> ApiFuture<'a, MessageId> {
            self.inner.send_document(chat, file_name, bytes)
        }
        fn set_my_commands<'a>(
            &'a self,
            scope: BotCommandScope,
            lang: Option<Lang>,
            commands: &'a [BotCommand],
        ) -> ApiFuture<'a, ()> {
            self.inner.set_my_commands(scope, lang, commands)
        }
        fn get_file_meta<'a>(&'a self, file_id: &'a FileId) -> ApiFuture<'a, FileInfo> {
            self.inner.get_file_meta(file_id)
        }
        fn download<'a>(&'a self, path: &'a str, limit: u64) -> ApiFuture<'a, Vec<u8>> {
            self.inner.download(path, limit)
        }
    }

    /// Production tree with a test branch for text `trigger` in front.
    fn tree_with<F, Fut>(trigger: &'static str, body: F) -> UpdateHandler<HandlerError>
    where
        F: Fn(Deps<SqliteStorage>) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<(), AppError>> + Send + 'static,
    {
        let branch = Update::filter_message()
            .filter(move |m: Message| m.text() == Some(trigger))
            .endpoint(move |update: Update, deps: Deps<SqliteStorage>| {
                let body = body.clone();
                async move { handlers::guard(&update, &deps, |ctx| body(ctx.deps)).await }
            });
        dptree::entry()
            .branch(branch)
            .branch(handlers::schema::<SqliteStorage>())
    }

    // ---- Single instance ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn conflict_409_stops_with_error() {
        let mock = MockApi::start(MockState {
            conflict: true,
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let (_tx, shutdown) = manual_shutdown();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            serve(
                mock.bot(),
                deps(&fake).await,
                handlers::schema::<SqliteStorage>(),
                shutdown,
                options(Duration::from_secs(2)),
                None,
            ),
        )
        .await
        .expect("serve must stop on 409");
        let error = result.unwrap_err();
        assert!(matches!(error, RunError::Conflict), "{error:?}");
        assert_ne!(error.exit(), Exit::Success);
        assert!(error.to_string().contains("409"));
        assert!(mock.methods().iter().any(|m| m == "getupdates"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_registers_command_menus_at_start() {
        let mock = MockApi::start(MockState::default());
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        assert_eq!(config.maintainers.ids().len(), 1);
        let telegram: SharedTelegram = Arc::new(TeloxideApi::new(mock.bot()));
        tokio::time::timeout(
            Duration::from_secs(10),
            spawn_command_menus(telegram, &config),
        )
        .await
        .expect("registration must finish")
        .unwrap();
        let calls = mock
            .methods()
            .iter()
            .filter(|m| m.as_str() == "setmycommands")
            .count();
        // (3 common scopes + 1 per maintainer) x 3 languages.
        assert_eq!(calls, 12);
    }

    #[test]
    fn conflict_is_logged_and_stops_listener() {
        let (stop, flag) = teloxide::stop::mk_stop_token();
        let errors = Arc::new(ListenerErrors {
            stop,
            fatal: Mutex::new(None),
        });
        let capture = LogCapture::new();
        capture.in_scope(LogFormat::Text, Level::TRACE, || {
            drop(
                errors
                    .clone()
                    .handle_error(RequestError::Api(TgApiError::TerminatedByOtherGetUpdates)),
            );
        });
        assert!(flag.is_stopped());
        assert!(matches!(errors.take_fatal(), Some(RunError::Conflict)));
        let logs = capture.contents();
        assert!(logs.contains("update_conflict"), "{logs}");
        assert!(logs.contains("conflict"), "{logs}");
        assert!(!logs.contains(TOKEN), "{logs}");
    }

    #[test]
    fn invalid_token_stops_listener_transient_error_does_not() {
        let (stop, flag) = teloxide::stop::mk_stop_token();
        let errors = Arc::new(ListenerErrors {
            stop,
            fatal: Mutex::new(None),
        });
        drop(
            errors
                .clone()
                .handle_error(RequestError::Api(TgApiError::Unknown(
                    "Internal Server Error".to_owned(),
                ))),
        );
        assert!(!flag.is_stopped());
        assert!(errors.take_fatal().is_none());
        drop(
            errors
                .clone()
                .handle_error(RequestError::Api(TgApiError::InvalidToken)),
        );
        // A later conflict does not replace the first fatal error.
        drop(
            errors
                .clone()
                .handle_error(RequestError::Api(TgApiError::TerminatedByOtherGetUpdates)),
        );
        assert!(flag.is_stopped());
        assert!(matches!(errors.take_fatal(), Some(RunError::InvalidToken)));
    }

    #[tokio::test]
    async fn invalid_token_fails_start() {
        let mock = MockApi::start(MockState {
            unauthorized: true,
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let (_tx, shutdown) = manual_shutdown();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            serve(
                mock.bot(),
                deps(&fake).await,
                handlers::schema::<SqliteStorage>(),
                shutdown,
                options(Duration::from_secs(2)),
                None,
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(RunError::InvalidToken)), "{result:?}");
    }

    // ---- Graceful shutdown ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_waits_for_running_handler_and_its_commit() {
        let mock = MockApi::start(MockState {
            updates: VecDeque::from([message(1, 42, "slow")]),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let deps = deps(&fake).await;
        let db = deps.db.clone();
        let started = Arc::new(Notify::new());
        let notify = started.clone();
        let tree = tree_with("slow", move |deps: Deps<SqliteStorage>| {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_millis(800)).await;
                let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
                tx.set_meta(MetaKey::LastTickAt, "42")
                    .await
                    .map_err(AppError::from_storage)?;
                Transaction::commit(tx)
                    .await
                    .map_err(|e| AppError::internal("test.commit", e))?;
                Ok(())
            }
        });
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve(
            mock.bot(),
            deps,
            tree,
            shutdown,
            options(Duration::from_secs(7)),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let outcome = serving.await.unwrap().unwrap();
        let elapsed = signalled.elapsed();
        assert!(elapsed <= SHUTDOWN_BUDGET, "{elapsed:?}");
        assert!(
            elapsed >= Duration::from_millis(500),
            "did not wait: {elapsed:?}"
        );
        assert_eq!(outcome.signal, Some(ShutdownSignal::Terminate));
        let mut conn = db.session().await.unwrap();
        assert_eq!(
            conn.get_meta(MetaKey::LastTickAt).await.unwrap(),
            Some("42".to_owned())
        );
        assert!(mock.methods().iter().filter(|m| *m == "getupdates").count() >= 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signal_during_hanging_delete_webhook_stops_within_budget() {
        let mock = MockApi::start(MockState {
            webhook_info_delay: Duration::from_secs(15),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve(
            mock.bot(),
            deps(&fake).await,
            handlers::schema::<SqliteStorage>(),
            shutdown,
            ServeOptions::default(),
            None,
        ));
        let methods = || mock.methods();
        wait_until("getWebhookInfo sent", || {
            methods().iter().any(|m| m == "getwebhookinfo")
        })
        .await;
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let outcome = tokio::time::timeout(SHUTDOWN_BUDGET, serving)
            .await
            .expect("serve must stop within the budget")
            .unwrap()
            .unwrap();
        assert!(signalled.elapsed() < Duration::from_secs(2));
        assert_eq!(outcome.signal, Some(ShutdownSignal::Terminate));
        assert!(!mock.methods().iter().any(|m| m == "getupdates"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_path_commits_exits_zero_and_checkpoints_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.sqlite");
        let db = open_database(&path, true).await.unwrap();
        let mock = MockApi::start(MockState {
            updates: VecDeque::from([message(1, 42, "slow")]),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let telegram: SharedTelegram = fake.clone();
        let deps = Deps::new(telegram, db, Arc::new(FakeClock::new(Utc::now())), Lang::Ru);
        let started = Arc::new(Notify::new());
        let notify = started.clone();
        let tree = tree_with("slow", move |deps: Deps<SqliteStorage>| {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_millis(500)).await;
                // A row neither the engine nor Maintenance writes.
                let mut tx = deps.db.begin().await.map_err(AppError::from_storage)?;
                tx.ensure_chat(
                    RUN_PATH_CHAT,
                    ChatKind::Private,
                    Some("ru"),
                    &ChatDefaults::default(),
                    Utc::now(),
                )
                .await
                .map_err(AppError::from_storage)?;
                Transaction::commit(tx)
                    .await
                    .map_err(|e| AppError::internal("test.commit", e))?;
                Ok(())
            }
        });
        let config = test_config(dir.path(), "");
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_and_close(
            mock.bot(),
            deps,
            tree,
            background,
            shutdown,
            ServeOptions {
                poll_timeout: Duration::from_secs(1),
                drain_budget: DRAIN_BUDGET,
            },
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let result = serving.await.unwrap();
        let elapsed = signalled.elapsed();
        assert!(result.is_ok(), "{result:?}");
        assert!(
            elapsed + RUNTIME_SHUTDOWN_GRACE <= SHUTDOWN_BUDGET,
            "{elapsed:?}"
        );
        assert_eq!(Exit::Success.code(), 0);
        let wal = dir.path().join("bot.sqlite-wal");
        let wal_len = std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "WAL must be checkpointed on close");
        let db = SqliteStorage::open(&path, OpenMode::Existing)
            .await
            .unwrap();
        let chat = db
            .session()
            .await
            .unwrap()
            .get_chat(RUN_PATH_CHAT)
            .await
            .unwrap();
        assert!(chat.is_some(), "the handler commit must be durable");
        db.close().await;
    }

    const RUN_PATH_CHAT: i64 = 515_151;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_instance_refused_before_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.sqlite");
        let db = open_database(&path, true).await.unwrap();
        seed_due_reminder(&db).await;
        let birthday_id: i64 = sqlx::query_scalar("SELECT id FROM birthdays")
            .fetch_one(db.pool())
            .await
            .unwrap();
        let mut tx = db.begin().await.unwrap();
        tx.create_sending_delivery(
            REMINDER_CHAT,
            NaiveDate::from_ymd_opt(2026, 3, 14).unwrap(),
            background_now(),
            &[deliveries::NewItem {
                birthday_id,
                occurrence_date: NaiveDate::from_ymd_opt(2026, 3, 14).unwrap(),
                days_before: 0,
            }],
            background_now(),
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();
        db.close().await;

        let held = InstanceLock::acquire(&path).unwrap();
        let config = test_config(
            dir.path(),
            &format!("[database]\npath = {:?}\n", path.display().to_string()),
        );
        let token = SecretString::from("1:x".to_owned());
        let result = tokio::time::timeout(Duration::from_secs(10), run_bot(&config, token, false))
            .await
            .expect("must refuse at once");
        assert!(
            matches!(result, Err(RunError::AlreadyRunning { .. })),
            "{result:?}"
        );
        assert_eq!(
            RunError::AlreadyRunning { path: path.clone() }.exit(),
            Exit::Failure
        );

        let db = SqliteStorage::open(&path, OpenMode::Existing)
            .await
            .unwrap();
        assert_eq!(delivery_statuses(&db).await, vec!["sending".to_owned()]);
        assert!(meta_value(&db, MetaKey::LastTickAt).await.is_none());
        db.close().await;
        assert!(snapshot_names(&dir.path().join("backups")).is_empty());

        // Released with the first instance: the next one gets it.
        drop(held);
        let again = InstanceLock::acquire(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(InstanceLock::path_for(&path))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(again);
    }

    #[tokio::test]
    async fn idle_bot_stops_quickly_and_reports_allowed_updates() {
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve(
            mock.bot(),
            deps(&fake).await,
            handlers::schema::<SqliteStorage>(),
            shutdown,
            ServeOptions::default(),
            None,
        ));
        let methods = || mock.methods();
        wait_until("polling started", || {
            methods().iter().any(|m| m == "getupdates")
        })
        .await;
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let outcome = serving.await.unwrap().unwrap();
        assert!(signalled.elapsed() < Duration::from_secs(2));
        let allowed: BTreeSet<&str> = outcome.allowed_updates.iter().map(String::as_str).collect();
        assert_eq!(
            allowed,
            BTreeSet::from(["callback_query", "chat_member", "message", "my_chat_member"])
        );
    }

    #[tokio::test]
    async fn handler_exceeding_budget_ends_with_timeout() {
        let mock = MockApi::start(MockState {
            updates: VecDeque::from([message(1, 42, "hang")]),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let started = Arc::new(Notify::new());
        let notify = started.clone();
        let tree = tree_with("hang", move |_deps: Deps<SqliteStorage>| {
            let notify = notify.clone();
            async move {
                notify.notify_one();
                tokio::time::sleep(Duration::from_secs(60)).await;
                Ok(())
            }
        });
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve(
            mock.bot(),
            deps(&fake).await,
            tree,
            shutdown,
            options(Duration::from_millis(300)),
            None,
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let result = serving.await.unwrap();
        assert!(
            matches!(result, Err(RunError::ShutdownTimeout)),
            "{result:?}"
        );
        assert!(signalled.elapsed() < Duration::from_secs(3));
        assert_eq!(RunError::ShutdownTimeout.exit(), Exit::Failure);
    }

    // ---- Panic isolation through the real dispatcher ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panic_does_not_kill_dispatcher_next_update_of_same_chat_served() {
        let mock = MockApi::start(MockState {
            updates: VecDeque::from([
                message(1, 42, "boom"),
                message(2, 42, "/start"),
                message(3, 43, "/start"),
            ]),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let tree = tree_with("boom", |_deps: Deps<SqliteStorage>| async move {
            panic!("forced panic {SECRET_TEXT}");
        });
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve(
            mock.bot(),
            deps(&fake).await,
            tree,
            shutdown,
            options(Duration::from_secs(7)),
            None,
        ));
        wait_until("three replies", || fake.sent().len() >= 3).await;
        tx.send(()).unwrap();
        serving.await.unwrap().unwrap();

        let to_42 = fake.sent_to(ChatId(42));
        assert_eq!(to_42.len(), 2);
        let incident_prefix =
            i18n::t(Lang::Ru, Key::InternalError, &[]).replace("{incident_id}", "");
        assert!(
            to_42[0].text.starts_with(&incident_prefix),
            "{}",
            to_42[0].text
        );
        assert!(!to_42[0].text.contains(SECRET_TEXT));
        // `/start` of a private owner: the greeting followed by the menu.
        let greeting = i18n::t(Lang::Ru, Key::StartGreeting, &[]);
        assert!(to_42[1].text.starts_with(&greeting), "{}", to_42[1].text);
        let to_43 = &fake.sent_to(ChatId(43))[0].text;
        assert!(to_43.starts_with(&greeting), "{to_43}");
    }

    // ---- Engine, backup and retention with a shared shutdown ----

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_runs_and_stops_with_shared_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "[scheduler]\ntick_seconds = 1\n");
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let deps = background_deps(fake.clone(), &config).await;
        let db = deps.db.clone();
        seed_due_reminder(&db).await;
        seed_expired_dialog(&db).await;
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            options(DRAIN_BUDGET),
        ));
        wait_until("reminder sent", || {
            !fake.sent_to(ChatId(REMINDER_CHAT)).is_empty()
        })
        .await;
        let backups = dir.path().join("backups");
        wait_until("daily snapshot", || !snapshot_names(&backups).is_empty()).await;
        let start = Instant::now();
        while dialog_count(&db).await != 0 {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "dialog not purged"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(meta_value(&db, MetaKey::LastTickAt).await.is_some());
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let outcome = tokio::time::timeout(SHUTDOWN_BUDGET, serving)
            .await
            .expect("must stop within the budget")
            .unwrap()
            .unwrap();
        assert!(
            signalled.elapsed() < Duration::from_secs(2),
            "{:?}",
            signalled.elapsed()
        );
        assert_eq!(outcome.signal, Some(ShutdownSignal::Terminate));
        assert_eq!(delivery_statuses(&db).await, ["sent"]);
        assert_eq!(fake.sent_to(ChatId(REMINDER_CHAT)).len(), 1);
        assert!(meta_value(&db, MetaKey::LastBackupAt).await.is_some());
        db.close().await;
    }

    #[tokio::test]
    async fn maintenance_prunes_the_handlers_rate_limiter() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        let deps = background_deps(FakeTelegram::shared(), &config).await;
        let (deps, mut background) = Background::start(deps, &config);
        assert!(matches!(
            deps.rate_limit
                .check_user(ChatId(REMINDER_CHAT), Some(UserId(42))),
            crate::rate_limit::Decision::Allowed
        ));
        let report = background.maintenance.tick().await;
        assert_eq!(report.rate_limit_keys, Some(1));
        deps.db.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_starts_only_after_get_me_maintenance_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "[scheduler]\ntick_seconds = 1\n");
        let mock = MockApi::start(MockState {
            webhook_info_delay: Duration::from_secs(15),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let deps = background_deps(fake.clone(), &config).await;
        let db = deps.db.clone();
        seed_due_reminder(&db).await;
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            ServeOptions::default(),
        ));
        let backups = dir.path().join("backups");
        wait_until("daily snapshot", || !snapshot_names(&backups).is_empty()).await;
        // The Bot API start-up hangs: no tick, no delivery.
        assert!(meta_value(&db, MetaKey::LastTickAt).await.is_none());
        assert!(delivery_statuses(&db).await.is_empty());
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let outcome = tokio::time::timeout(SHUTDOWN_BUDGET, serving)
            .await
            .expect("must stop within the budget")
            .unwrap()
            .unwrap();
        assert!(signalled.elapsed() < Duration::from_secs(2));
        assert_eq!(outcome.signal, Some(ShutdownSignal::Terminate));
        assert!(!mock.methods().iter().any(|m| m == "getme"));
        assert!(meta_value(&db, MetaKey::LastTickAt).await.is_none());
        assert!(fake.sent_to(ChatId(REMINDER_CHAT)).is_empty());
        db.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_finishes_and_records_attempt_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let started = Arc::new(Notify::new());
        let slow: SharedTelegram = Arc::new(SlowSend {
            inner: fake.clone(),
            started: started.clone(),
            wait: Duration::from_millis(1500),
        });
        let deps = background_deps(slow, &config).await;
        let db = deps.db.clone();
        seed_due_reminder(&db).await;
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            options(DRAIN_BUDGET),
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let result = serving.await.unwrap();
        let elapsed = signalled.elapsed();
        assert!(result.is_ok(), "{result:?}");
        assert!(
            elapsed >= Duration::from_millis(1000),
            "did not wait: {elapsed:?}"
        );
        assert!(elapsed + POOL_CLOSE_BUDGET + RUNTIME_SHUTDOWN_GRACE <= SHUTDOWN_BUDGET);
        // The message went out and its delivery is closed: nothing repeats
        // after the restart.
        assert_eq!(fake.sent_to(ChatId(REMINDER_CHAT)).len(), 1);
        assert_eq!(delivery_statuses(&db).await, ["sent"]);
        db.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn engine_exceeding_budget_ends_with_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let started = Arc::new(Notify::new());
        let slow: SharedTelegram = Arc::new(SlowSend {
            inner: fake.clone(),
            started: started.clone(),
            wait: Duration::from_secs(60),
        });
        let deps = background_deps(slow, &config).await;
        let db = deps.db.clone();
        seed_due_reminder(&db).await;
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            options(Duration::from_millis(300)),
        ));
        tokio::time::timeout(Duration::from_secs(10), started.notified())
            .await
            .unwrap();
        let signalled = Instant::now();
        tx.send(()).unwrap();
        let result = serving.await.unwrap();
        assert!(
            matches!(result, Err(RunError::ShutdownTimeout)),
            "{result:?}"
        );
        assert!(signalled.elapsed() < Duration::from_secs(3));
        // The aborted attempt stays `sending` and is retried after the
        // restart.
        assert_eq!(delivery_statuses(&db).await, ["sending"]);
        db.close().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scheduler_start_failure_stops_the_bot_with_error() {
        // current_thread: every task logs on the test thread (LogCapture).
        let capture = LogCapture::new();
        let _guard = capture.set_default(LogFormat::Text, Level::INFO);
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let deps = background_deps(fake.clone(), &config).await;
        let db = deps.db.clone();
        // `recover` cannot read the deliveries any more.
        sqlx::query("ALTER TABLE deliveries RENAME TO deliveries_gone")
            .execute(db.pool())
            .await
            .unwrap();
        let (deps, background) = Background::start(deps, &config);
        let (_tx, shutdown) = manual_shutdown();
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            serve_with_background(
                mock.bot(),
                deps,
                handlers::schema::<SqliteStorage>(),
                background,
                shutdown,
                options(DRAIN_BUDGET),
            ),
        )
        .await
        .expect("the bot must stop on its own");
        assert!(matches!(result, Err(RunError::Scheduler(_))), "{result:?}");
        let error = result.unwrap_err();
        assert_eq!(error.exit(), Exit::Failure);
        let logs = capture.contents();
        assert!(logs.contains("scheduler_failed"), "{logs}");
        assert!(logs.contains("fatal"), "{logs}");
        db.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scheduler_off_keeps_bot_and_maintenance_running() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "[scheduler]\nmode = \"off\"\n");
        let mock = MockApi::start(MockState::default());
        let fake = FakeTelegram::shared();
        let deps = background_deps(fake.clone(), &config).await;
        let db = deps.db.clone();
        seed_due_reminder(&db).await;
        let (deps, background) = Background::start(deps, &config);
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            options(DRAIN_BUDGET),
        ));
        let methods = || mock.methods();
        wait_until("polling continues", || {
            methods().iter().filter(|m| *m == "getupdates").count() >= 3
        })
        .await;
        let backups = dir.path().join("backups");
        wait_until("daily snapshot", || !snapshot_names(&backups).is_empty()).await;
        assert!(!serving.is_finished());
        tx.send(()).unwrap();
        let outcome = serving.await.unwrap().unwrap();
        assert_eq!(outcome.signal, Some(ShutdownSignal::Terminate));
        assert!(fake.sent_to(ChatId(REMINDER_CHAT)).is_empty());
        assert!(delivery_statuses(&db).await.is_empty());
        db.close().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backup_command_uses_the_backup_owner_of_run() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path(), "");
        let mock = MockApi::start(MockState {
            updates: VecDeque::from([message(1, MAINTAINER, "/backup")]),
            ..MockState::default()
        });
        let fake = FakeTelegram::shared();
        let deps = background_deps(fake.clone(), &config).await;
        let db = deps.db.clone();
        {
            let mut tx = db.begin().await.unwrap();
            tx.set_meta_time(MetaKey::LastBackupAt, background_now())
                .await
                .unwrap();
            Transaction::commit(tx).await.unwrap();
        }
        let (deps, background) = Background::start(deps, &config);
        assert!(deps.maintainer.backup.is_some());
        let (tx, shutdown) = manual_shutdown();
        let serving = tokio::spawn(serve_with_background(
            mock.bot(),
            deps,
            handlers::schema::<SqliteStorage>(),
            background,
            shutdown,
            options(DRAIN_BUDGET),
        ));
        wait_until("backup reply", || {
            !fake.sent_to(ChatId(MAINTAINER)).is_empty()
        })
        .await;
        tx.send(()).unwrap();
        serving.await.unwrap().unwrap();
        let reply = &fake.sent_to(ChatId(MAINTAINER))[0].text;
        assert!(reply.starts_with("backup done:"), "{reply}");
        assert_eq!(snapshot_names(&dir.path().join("backups")).len(), 1);
        db.close().await;
    }

    #[test]
    fn fatal_shutdown_has_its_own_log_name() {
        assert_eq!(ShutdownSignal::Fatal.as_str(), "fatal");
        assert_eq!(RunError::SchedulerPanic.exit(), Exit::Failure);
    }

    // ---- Fail-fast database opening ----

    #[tokio::test]
    async fn run_without_db_and_without_init_fails_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("bot.sqlite");
        let error = open_database(&path, false).await.unwrap_err();
        assert!(
            matches!(error, RunError::DatabaseMissing { .. }),
            "{error:?}"
        );
        assert_eq!(error.exit(), Exit::DatabaseNotReady);
        assert!(!path.exists());
        assert!(!path.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn run_init_creates_and_migrates_new_db() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.sqlite");
        let db = open_database(&path, true).await.unwrap();
        assert!(db.pending_migrations().await.unwrap().is_empty());
        db.close().await;
        let db = open_database(&path, false).await.unwrap();
        assert!(db.pending_migrations().await.unwrap().is_empty());
        db.close().await;
    }

    #[tokio::test]
    async fn broken_db_file_fails_and_is_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.sqlite");
        let garbage = b"this is not an sqlite database, just synthetic bytes....".repeat(200);
        std::fs::write(&path, &garbage).unwrap();
        let error = open_database(&path, false).await.unwrap_err();
        assert_eq!(error.exit(), Exit::Failure, "{error:?}");
        assert_eq!(std::fs::read(&path).unwrap(), garbage);
    }

    #[tokio::test]
    async fn populated_db_with_pending_migrations_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bot.sqlite");
        {
            let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
                .await
                .unwrap();
            sqlx::query("CREATE TABLE foreign_data (x INTEGER) STRICT")
                .execute(db.pool())
                .await
                .unwrap();
            db.close().await;
        }
        let error = open_database(&path, true).await.unwrap_err();
        assert!(
            matches!(error, RunError::MigrationsPending { count } if count > 0),
            "{error:?}"
        );
        assert_eq!(error.exit(), Exit::DatabaseNotReady);
        let db = SqliteStorage::open(&path, OpenMode::Existing)
            .await
            .unwrap();
        assert!(db.applied_migrations().await.unwrap().is_empty());
        db.close().await;
    }

    #[test]
    fn run_with_missing_config_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.toml");
        let error = run(Some(&path), &RunArgs { init: false }).unwrap_err();
        assert!(matches!(error, RunError::Config(_)), "{error:?}");
        assert_eq!(error.exit(), Exit::Failure);
    }

    // ---- Misc ----

    #[test]
    fn budgets_fit_into_docker_stop() {
        assert!(DRAIN_BUDGET + POOL_CLOSE_BUDGET + RUNTIME_SHUTDOWN_GRACE <= SHUTDOWN_BUDGET);
        assert!(SHUTDOWN_BUDGET < Duration::from_secs(10));
        assert!(POLL_TIMEOUT < Duration::from_secs(17));
    }

    #[test]
    fn allowed_update_names_match_bot_api() {
        assert_eq!(allowed_update_name(AllowedUpdate::Message), "message");
        assert_eq!(
            allowed_update_name(AllowedUpdate::CallbackQuery),
            "callback_query"
        );
        assert_eq!(
            allowed_update_name(AllowedUpdate::MyChatMember),
            "my_chat_member"
        );
        assert_eq!(
            allowed_update_name(AllowedUpdate::ChatMember),
            "chat_member"
        );
    }

    #[test]
    fn run_errors_do_not_contain_token() {
        let errors = [
            RunError::InvalidToken,
            RunError::Conflict,
            RunError::Startup { code: "network" },
            RunError::ShutdownTimeout,
            RunError::MigrationsPending { count: 1 },
            RunError::SchedulerPanic,
        ];
        for error in errors {
            assert!(!error.to_string().contains(TOKEN));
            assert!(!format!("{error:?}").contains(TOKEN));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_is_delivered_to_signals() {
        let signals = Signals::register().unwrap();
        let waiting = tokio::spawn(signals.recv());
        // Registered handlers keep the process alive on SIGTERM.
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let signal = tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(signal, ShutdownSignal::Terminate);
    }
}
