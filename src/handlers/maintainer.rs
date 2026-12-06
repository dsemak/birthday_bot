//! Maintainer commands `/status` and `/backup`.
//!
//! Both work only in a maintainer's private chat; [`handle`] repeats that
//! check and stays silent on failure, so a routing mistake never answers in
//! a group. Answers hold only aggregates, never chat data, and the backup
//! file never leaves the host.

use std::sync::Arc;

use teloxide::types::{ChatId, Message};

use super::{Command, Ctx};
use crate::auth::actor::{actor_from_message, chat_kind};
use crate::auth::{Actor, ChatKind};
use crate::error::AppError;
use crate::ops;
use crate::ops::backup::{BackupHandle, BackupReason};
use crate::ops::health::{BackupReport, ProcessMetrics};
use crate::storage::Storage;
use crate::telegram::{Html, SendOptions};

/// A maintainer command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintainerCommand {
    /// `/status`: aggregates.
    Status,
    /// `/backup`: online snapshot to disk.
    Backup,
}

impl MaintainerCommand {
    /// The maintainer command behind `command`, if it is one.
    pub const fn from_command(command: &Command) -> Option<Self> {
        match command {
            Command::Status => Some(Self::Status),
            Command::Backup => Some(Self::Backup),
            _ => None,
        }
    }

    /// Stable name for logs.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Backup => "backup",
        }
    }
}

/// Process-level services of the maintainer commands. Cheap to clone.
#[derive(Debug, Clone)]
pub struct MaintainerServices {
    /// Backup owner task; `None` until started, then `/backup` reports that.
    pub backup: Option<BackupHandle>,
    /// In-memory counters since start.
    pub metrics: Arc<ProcessMetrics>,
}

impl MaintainerServices {
    /// Services with the given backup handle and counters.
    pub fn new(backup: Option<BackupHandle>, metrics: Arc<ProcessMetrics>) -> Self {
        Self { backup, metrics }
    }
}

/// Whether `message` comes from a maintainer in their own private chat.
fn is_maintainer_private<S: Storage>(ctx: &Ctx<S>, message: &Message) -> bool {
    let actor = actor_from_message(message);
    let own_private = match (chat_kind(&message.chat), actor) {
        (ChatKind::Private, Actor::User(user)) => {
            i64::try_from(user.0).is_ok_and(|id| id == message.chat.id.0)
        }
        _ => false,
    };
    own_private && ctx.deps.is_maintainer(&actor)
}

/// Runs a maintainer command; silent outside a maintainer's private chat.
///
/// # Errors
///
/// A failed aggregate query or `sendMessage`. A failed snapshot is not an
/// error: its code is the answer.
pub async fn handle<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    command: MaintainerCommand,
    services: &MaintainerServices,
) -> Result<(), AppError> {
    if !is_maintainer_private(ctx, message) {
        tracing::debug!(
            event = "maintainer_command_ignored",
            command = command.name()
        );
        return Ok(());
    }
    let text = match command {
        MaintainerCommand::Status => build_status_text(ctx, services).await?,
        MaintainerCommand::Backup => run_backup(services).await,
    };
    send_reply(ctx, message.chat.id, &text).await
}

/// Collects the aggregates of `/status` and renders them as text.
async fn build_status_text<S: Storage>(
    ctx: &Ctx<S>,
    services: &MaintainerServices,
) -> Result<String, AppError> {
    let counters = services
        .metrics
        .counters(ctx.deps.rate_limit.limited_total());
    let report = ops::health::collect_status(&ctx.deps.db, ctx.deps.clock.now_utc(), counters)
        .await
        .map_err(AppError::from_storage)?;
    tracing::info!(event = "maintainer_status", "status requested");
    Ok(report.to_string())
}

/// Takes a snapshot through the backup owner and renders the outcome.
async fn run_backup(services: &MaintainerServices) -> String {
    let report = match &services.backup {
        Some(handle) => {
            let outcome = handle.snapshot(BackupReason::Maintainer).await;
            BackupReport::from_outcome(outcome.as_ref())
        }
        None => BackupReport::Unavailable,
    };
    let error_code = match &report {
        BackupReport::Done { .. } => None,
        BackupReport::Failed { code } => Some(*code),
        BackupReport::Unavailable => Some("backup.unavailable"),
    };
    tracing::info!(
        event = "maintainer_backup",
        error_code,
        "backup requested by maintainer"
    );
    report.to_string()
}

/// Sends the operator text to the maintainer's private chat.
async fn send_reply<S: Storage>(ctx: &Ctx<S>, chat: ChatId, text: &str) -> Result<(), AppError> {
    ctx.deps
        .telegram
        .send_text(chat, &Html::text(text), SendOptions::new())
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("handlers.maintainer_reply", error))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use chrono::TimeDelta;
    use teloxide::types::{Update, UpdateKind};
    use tempfile::TempDir;

    use super::*;
    use crate::config::BackupConfig;
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::ops::backup::spawn_owner;
    use crate::ops::health::fixture;
    use crate::storage::meta::MetaKey;
    use crate::storage::{MetaRepository, Storage};
    use crate::telegram::errors::ApiError;
    use crate::telegram::fake::Method;

    const GROUP: i64 = -100_500;
    const MAINTAINER: u64 = 734_512_903;
    const OTHER: u64 = 734_512_904;

    fn services(backup: Option<BackupHandle>) -> MaintainerServices {
        MaintainerServices::new(
            backup,
            Arc::new(ProcessMetrics::new(now() - TimeDelta::hours(1))),
        )
    }

    fn message_of(update: &Update) -> Message {
        match &update.kind {
            UpdateKind::Message(message) => message.clone(),
            _ => panic!("not a message"),
        }
    }

    /// Runs `update` through [`guard`] and [`handle`].
    async fn run(h: &Harness, update: Update, services: &MaintainerServices) {
        let message = message_of(&update);
        let command = command_of(&message);
        guard(&update, &h.deps, |ctx| async move {
            handle(&ctx, &message, command, services).await
        })
        .await
        .unwrap();
    }

    fn command_of(message: &Message) -> MaintainerCommand {
        use teloxide::utils::command::BotCommands;
        let command = Command::parse(message.text().unwrap(), BOT_USERNAME).unwrap();
        MaintainerCommand::from_command(&command).unwrap()
    }

    fn backup_settings(dir: &Path) -> BackupConfig {
        BackupConfig {
            dir: dir.to_path_buf(),
            ..BackupConfig::default()
        }
    }

    fn backup_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn only_status_and_backup_are_maintainer_commands() {
        assert_eq!(
            MaintainerCommand::from_command(&Command::Status),
            Some(MaintainerCommand::Status)
        );
        assert_eq!(
            MaintainerCommand::from_command(&Command::Backup),
            Some(MaintainerCommand::Backup)
        );
        assert_eq!(MaintainerCommand::from_command(&Command::Help), None);
        assert_eq!(MaintainerCommand::from_command(&Command::List), None);
        assert_eq!(MaintainerCommand::Status.name(), "status");
        assert_eq!(MaintainerCommand::Backup.name(), "backup");
    }

    #[tokio::test]
    async fn status_in_private_chat_shows_aggregates_without_ids() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        fixture::seed(&h.deps.db, now(), now() - TimeDelta::hours(1)).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/status"),
            &services(None),
        )
        .await;
        let sent = h.fake.sent_to(ChatId(MAINTAINER as i64));
        assert_eq!(sent.len(), 1);
        let text = &sent[0].text;
        assert!(text.contains("chats: active 3, disabled 2, bot_removed 1, migrated 1"));
        assert!(text.contains("records: 5, needs_review 2"));
        assert!(text.contains("deliveries 24h: sent 4, retry 2, failed 1"));
        assert!(text.contains(&format!("Birthday Bot {}", ops::health::VERSION)));
        assert!(text.contains("last backup: never"));
        // Every fixture id, positive and negative, must stay hidden.
        for id in fixture::CHAT_IDS.iter().chain(fixture::USER_IDS.iter()) {
            assert!(!text.contains(&id.to_string()), "{id} leaked:\n{text}");
            assert!(
                !text.contains(&id.unsigned_abs().to_string()),
                "{id} leaked:\n{text}"
            );
        }
        assert!(!text.contains(&MAINTAINER.to_string()));
        for name in fixture::NAMES {
            assert!(!text.contains(name), "{text}");
        }
        assert!(text.chars().count() < 4096);
        let logs = capture.contents();
        assert!(logs.contains("maintainer_status"), "{logs}");
        for name in fixture::NAMES {
            assert!(!logs.contains(name), "{logs}");
        }
    }

    #[tokio::test]
    async fn status_counts_rate_limited_and_process_metrics() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        let services = services(None);
        services.metrics.record_handler_panic();
        services.metrics.record_auth_retry_later();
        services.metrics.record_auth_retry_later();
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/status"),
            &services,
        )
        .await;
        let text = &h.fake.sent_to(ChatId(MAINTAINER as i64))[0].text;
        assert!(
            text.contains(
                "handler panics 1, chat tick panics 0, rate limited 0, rights check failed 2"
            ),
            "{text}"
        );
        assert!(text.contains("since start (3600s)"), "{text}");
    }

    #[tokio::test]
    async fn group_and_foreign_private_get_nothing() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        let root = TempDir::new().unwrap();
        let backups = root.path().join("backups");
        let (handle, task) = spawn_owner(
            h.deps.db.clone(),
            backup_settings(&backups),
            h.deps.clock.clone(),
        );
        let services = services(Some(handle));
        run(
            &h,
            message(1, group(GROUP), user(MAINTAINER), "/status"),
            &services,
        )
        .await;
        run(
            &h,
            message(2, group(GROUP), user(MAINTAINER), "/backup"),
            &services,
        )
        .await;
        // Silence here; the "unknown command" hint comes from
        // commands::handle.
        run(
            &h,
            message(3, private(OTHER), user(OTHER), "/status"),
            &services,
        )
        .await;
        run(
            &h,
            message(4, private(OTHER), user(OTHER), "/backup"),
            &services,
        )
        .await;
        run(&h, anonymous_admin_message(5, GROUP, "/backup"), &services).await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
        drop(services);
        task.await.unwrap();
        assert!(backup_files(&backups).is_empty());
    }

    #[tokio::test]
    async fn without_maintainers_nobody_is_answered() {
        let h = Harness::new().await;
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/status"),
            &services(None),
        )
        .await;
        assert!(h.fake.calls().is_empty());
    }

    #[tokio::test]
    async fn status_from_maintainer_in_group_through_tree_is_silent() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        h.run(message(1, group(GROUP), user(MAINTAINER), "/status"))
            .await;
        h.run(message(2, group(GROUP), user(MAINTAINER), "/backup"))
            .await;
        assert!(h.fake.calls().is_empty(), "{:?}", h.fake.calls());
    }

    #[tokio::test]
    async fn backup_writes_snapshot_and_reports_file_name() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        let root = TempDir::new().unwrap();
        let backups = root.path().join("backups");
        let (handle, task) = spawn_owner(
            h.deps.db.clone(),
            backup_settings(&backups),
            h.deps.clock.clone(),
        );
        let services = services(Some(handle));
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/backup"),
            &services,
        )
        .await;
        let sent = h.fake.sent_to(ChatId(MAINTAINER as i64));
        assert_eq!(sent.len(), 1);
        let text = &sent[0].text;
        assert!(
            text.starts_with("backup done: bot-20260101-120000.sqlite, "),
            "{text}"
        );
        assert!(text.ends_with("old snapshots removed: 0"), "{text}");
        assert!(!text.contains(&root.path().to_string_lossy().into_owned()));
        assert_eq!(h.fake.call_count(Method::SendDocument), 0);
        assert!(h.fake.documents().is_empty());
        drop(services);
        task.await.unwrap();
        assert_eq!(backup_files(&backups), ["bot-20260101-120000.sqlite"]);
        let mut conn = h.deps.db.session().await.unwrap();
        assert_eq!(
            conn.get_meta_time(MetaKey::LastBackupAt).await.unwrap(),
            Some(now())
        );
        let logs = capture.contents();
        assert!(logs.contains("maintainer_backup"), "{logs}");
        assert!(logs.contains("backup_done"), "{logs}");
    }

    #[tokio::test]
    async fn backup_failure_reports_error_code() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        let root = TempDir::new().unwrap();
        let backups = root.path().join("backups");
        fs::write(&backups, b"not a directory").unwrap();
        let (handle, task) = spawn_owner(
            h.deps.db.clone(),
            backup_settings(&backups),
            h.deps.clock.clone(),
        );
        let services = services(Some(handle));
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/backup"),
            &services,
        )
        .await;
        assert_eq!(
            h.fake.sent_to(ChatId(MAINTAINER as i64))[0].text,
            "backup failed: backup.prepare_dir"
        );
        drop(services);
        task.await.unwrap();
        let mut conn = h.deps.db.session().await.unwrap();
        assert_eq!(
            conn.get_meta(MetaKey::LastBackupError)
                .await
                .unwrap()
                .as_deref(),
            Some("backup.prepare_dir")
        );
    }

    #[tokio::test]
    async fn backup_without_owner_reports_unavailable() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/backup"),
            &services(None),
        )
        .await;
        assert_eq!(
            h.fake.sent_to(ChatId(MAINTAINER as i64))[0].text,
            "backup failed: backup task is not running"
        );
        let root = TempDir::new().unwrap();
        let (handle, task) = spawn_owner(
            h.deps.db.clone(),
            backup_settings(root.path()),
            h.deps.clock.clone(),
        );
        task.abort();
        let _ = task.await;
        run(
            &h,
            message(2, private(MAINTAINER), user(MAINTAINER), "/backup"),
            &services(Some(handle)),
        )
        .await;
        assert_eq!(
            h.fake.sent_to(ChatId(MAINTAINER as i64))[1].text,
            "backup failed: backup.owner_stopped"
        );
    }

    #[tokio::test]
    async fn status_storage_failure_shows_incident_code_only() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        {
            let mut conn = h.deps.db.pool().acquire().await.unwrap();
            sqlx::query("DROP TABLE deliveries")
                .execute(&mut *conn)
                .await
                .unwrap();
        }
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/status"),
            &services(None),
        )
        .await;
        let sent = h.fake.sent_to(ChatId(MAINTAINER as i64));
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].text.contains("deliveries"), "{}", sent[0].text);
        assert!(!sent[0].text.contains("no such table"), "{}", sent[0].text);
    }

    #[tokio::test]
    async fn failed_send_is_internal_error() {
        let h = Harness::with_maintainers(&[MAINTAINER]).await;
        h.fake.fail_next(
            Method::SendText,
            Some(ChatId(MAINTAINER as i64)),
            ApiError::transient("server_error"),
            1,
        );
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(
            &h,
            message(1, private(MAINTAINER), user(MAINTAINER), "/status"),
            &services(None),
        )
        .await;
        assert!(
            capture.contents().contains("handlers.maintainer_reply"),
            "{}",
            capture.contents()
        );
    }
}
