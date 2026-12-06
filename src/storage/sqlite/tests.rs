//! Tests of the SQLite backend across areas.

use std::error::Error as _;
use std::path::Path;
use std::time::Duration;

use chrono::{NaiveDate, TimeDelta};
use sqlx::migrate::MigrateError;
use sqlx::SqliteConnection;

use super::*;
use crate::domain::{BirthDate, BirthdaySource, DayMonth, Limits, PersonName};
use crate::error::AppError;
use crate::storage::birthdays::{BirthdayTotals, NewBirthday};
use crate::storage::change_log::ChangeAction;
use crate::storage::chats::{
    ChatDefaults, ChatKind, ChatOrigin, ChatStatus, ChatStatusCounts, RemovedChat,
};
use crate::storage::deliveries::{CreateOutcome, DeliveryCounts, DeliveryWindowCounts, NewItem};
use crate::storage::dialogs::DialogRow;
use crate::storage::meta::MetaKey;
use crate::storage::test_util::{db, file_db, now};
use crate::storage::{
    unix_ts, BirthdayRepository, ChangeLogRepository, ChatRepository, DeliveryRepository,
    DialogRepository, MetaRepository, Repositories, StatsRepository, Transaction,
};

const CHAT: i64 = -1001;
const USER: i64 = 42;

fn date(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

fn new_birthday(name: &str) -> NewBirthday {
    NewBirthday::from_input(
        PersonName::parse(name).unwrap(),
        BirthDate::new(DayMonth::new(14, 3).unwrap(), None, 2026).unwrap(),
        None,
        None,
        BirthdaySource::Input,
        Some(USER),
        now(),
    )
}

/// Creates the test chat through any repository receiver.
async fn add_chat<R: Repositories>(repo: &mut R, chat_id: i64) {
    let created = repo
        .ensure_chat(
            chat_id,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
    assert!(created);
}

async fn pragma_text(conn: &mut SqliteConnection, name: &str) -> String {
    let row: (String,) = sqlx::query_as(&format!("PRAGMA {name}"))
        .fetch_one(conn)
        .await
        .unwrap();
    row.0
}

async fn pragma_int(conn: &mut SqliteConnection, name: &str) -> i64 {
    let row: (i64,) = sqlx::query_as(&format!("PRAGMA {name}"))
        .fetch_one(conn)
        .await
        .unwrap();
    row.0
}

#[tokio::test]
async fn pragmas_are_applied_on_every_connection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    // Take all pooled connections at once so each one is checked.
    let mut conns = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        conns.push(db.conn().await.unwrap());
    }
    for conn in &mut conns {
        assert_eq!(pragma_text(conn, "journal_mode").await, "wal");
        assert_eq!(pragma_int(conn, "synchronous").await, 2, "FULL");
        assert_eq!(pragma_int(conn, "foreign_keys").await, 1);
        assert_eq!(pragma_int(conn, "busy_timeout").await, 5000);
        assert_eq!(pragma_int(conn, "temp_store").await, 2, "MEMORY");
        assert_eq!(pragma_int(conn, "secure_delete").await, 1, "secure_delete");
        assert_eq!(
            pragma_int(conn, "journal_size_limit").await,
            0,
            "journal_size_limit"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn new_database_file_is_0600_and_directory_0700() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data").join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    let dir_mode = std::fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
    assert_eq!(dir_mode, 0o700);
    let wal = dir.path().join("data").join("bot.sqlite-wal");
    if wal.exists() {
        let wal_mode = std::fs::metadata(&wal).unwrap().permissions().mode() & 0o777;
        assert_eq!(wal_mode & 0o077, 0, "WAL inherits the file mode");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn weak_permissions_are_fixed_at_open() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap()
        .close()
        .await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _db = SqliteStorage::open(&path, OpenMode::Existing)
        .await
        .unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn checkpoint_and_close_moves_wal_into_main_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    sqlx::query("INSERT INTO meta (key, value) VALUES ('test_key', 'v')")
        .execute(db.pool())
        .await
        .unwrap();
    let wal = dir.path().join("bot.sqlite-wal");
    assert!(std::fs::metadata(&wal).unwrap().len() > 0, "WAL in use");

    db.close_and_flush().await.unwrap();
    assert!(db.pool().is_closed());
    // The dedicated last connection removes both side files.
    assert!(!wal.exists(), "WAL is removed");
    assert!(
        !dir.path().join("bot.sqlite-shm").exists(),
        "SHM is removed"
    );

    // The data lives in the main file alone.
    let copy = dir.path().join("copy.sqlite");
    std::fs::copy(&path, &copy).unwrap();
    let reopened = SqliteStorage::open(&copy, OpenMode::Existing)
        .await
        .unwrap();
    let value: String = sqlx::query_scalar("SELECT value FROM meta WHERE key = 'test_key'")
        .fetch_one(reopened.pool())
        .await
        .unwrap();
    assert_eq!(value, "v");
    reopened.close().await;
}

#[tokio::test]
async fn missing_file_is_not_created_in_existing_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.sqlite");
    let error = SqliteStorage::open(&path, OpenMode::Existing)
        .await
        .unwrap_err();
    assert!(matches!(error, StorageError::DatabaseMissing { .. }));
    assert!(!path.exists());
    assert!(AppError::from_storage(error)
        .to_string()
        .contains("database_missing"));
}

#[tokio::test]
async fn corrupt_file_fails_and_is_left_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let garbage = vec![0x5a_u8; 8192];
    std::fs::write(&path, &garbage).unwrap();
    let result = match SqliteStorage::open(&path, OpenMode::Existing).await {
        Ok(db) => db.migrate().await,
        Err(error) => Err(error),
    };
    assert!(result.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), garbage);
}

#[tokio::test]
async fn migrate_applies_embedded_schema_once() {
    let db = SqliteStorage::open_in_memory().await.unwrap();
    assert_eq!(db.applied_migrations().await.unwrap(), Vec::<i64>::new());
    assert_eq!(db.pending_migrations().await.unwrap(), vec![1]);
    // Inspecting the state is read-only: no migrations table yet.
    assert_eq!(db.pending_migrations().await.unwrap(), vec![1]);
    db.migrate().await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(db.applied_migrations().await.unwrap(), vec![1]);
    assert!(db.pending_migrations().await.unwrap().is_empty());
}

#[tokio::test]
async fn unknown_applied_migration_is_rejected() {
    let db = db().await;
    let mut conn = db.conn().await.unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (9999, 'future', 1, x'00', 0)",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);
    let error = db.migrate().await.unwrap_err();
    let StorageError::Migrate(source) = error else {
        panic!("expected a migration error: {error:?}");
    };
    assert!(matches!(
        source.downcast_ref::<MigrateError>(),
        Some(MigrateError::VersionMissing(9999))
    ));
}

#[test]
fn every_migration_file_is_embedded() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".sql"))
        .collect();
    files.sort();
    let embedded: Vec<String> = EMBEDDED_MIGRATIONS
        .iter()
        .map(|(version, description, _)| format!("{version:04}_{description}.sql"))
        .collect();
    assert_eq!(files, embedded);
}

#[tokio::test]
async fn schema_has_all_tables_and_they_are_strict() {
    let db = db().await;
    let mut conn = db.conn().await.unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_master WHERE type = 'table' \
         AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations' ORDER BY name",
    )
    .fetch_all(&mut *conn)
    .await
    .unwrap();
    let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "birthdays",
            "change_log",
            "chats",
            "deliveries",
            "delivery_items",
            "dialogs",
            "meta",
            "notify_offsets",
        ]
    );
    for (name, sql) in &rows {
        assert!(sql.trim_end().ends_with("STRICT"), "{name} is not STRICT");
    }
    // Roles are never stored: there is no users table.
    assert!(!names.contains(&"users"));
    let ok: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(ok, "ok");
}

#[tokio::test]
async fn name_index_is_not_unique() {
    let db = db().await;
    let mut conn = db.conn().await.unwrap();
    let unique: i64 = sqlx::query_scalar(
        "SELECT \"unique\" FROM pragma_index_list('birthdays') WHERE name = 'birthdays_chat_name_idx'",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(unique, 0);
}

#[tokio::test]
async fn write_tx_takes_the_write_lock_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let first = db.write_tx().await.unwrap();
    // A deferred BEGIN would return at once; IMMEDIATE must wait.
    let other = db.clone();
    let second = tokio::spawn(async move { other.write_tx().await.map(|_tx| ()) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished(), "second writer did not wait");
    first.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[test]
fn dates_round_trip_in_storage_format() {
    let date = NaiveDate::from_ymd_opt(2028, 2, 29).unwrap();
    assert_eq!(format_date(date), "2028-02-29");
    assert_eq!(parse_date("2028-02-29", "x").unwrap(), date);
    assert!(parse_date("2027-02-29", "x").is_err());
    assert_eq!(unix_ts(now()), 1_773_489_600);
}

#[tokio::test]
async fn begin_takes_the_write_lock_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path()).await;
    let first = db.begin().await.unwrap();
    let other = db.clone();
    let second = tokio::spawn(async move { other.begin().await.map(drop) });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!second.is_finished(), "second writer did not wait");
    first.commit().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    Storage::close(&db).await;
}

#[cfg(unix)]
#[tokio::test]
async fn snapshot_of_a_non_utf8_path_is_rejected_before_sqlite() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path()).await;
    let target = dir.path().join(OsStr::from_bytes(b"snap\xff.sqlite"));
    let error = db.snapshot_to(&target).await.unwrap_err();
    assert!(
        matches!(
            error,
            StorageError::Io {
                context: "snapshot path",
                ..
            }
        ),
        "{error:?}"
    );
    assert!(std::fs::read_dir(dir.path())
        .unwrap()
        .all(|entry| entry.unwrap().file_name() != target.file_name().unwrap()));
    Storage::close(&db).await;
}

#[tokio::test]
async fn integrity_check_of_a_healthy_database_is_ok() {
    let db = db().await;
    assert_eq!(db.check_integrity().await.unwrap(), Integrity::Ok);
}

#[tokio::test]
async fn database_is_empty_until_migrated() {
    let db = SqliteStorage::open_in_memory().await.unwrap();
    assert!(db.is_empty().await.unwrap());
    Storage::migrate(&db).await.unwrap();
    assert!(!db.is_empty().await.unwrap());
    assert!(Storage::pending_migrations(&db).await.unwrap().is_empty());
    assert_eq!(Storage::applied_migrations(&db).await.unwrap(), [1]);
}

#[tokio::test]
async fn size_is_page_count_times_page_size() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path()).await;
    let size = db.size_bytes().await.unwrap();
    let mut conn = db.conn().await.unwrap();
    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert!(size > 0);
    assert_eq!(size, u64::try_from(page_size * page_count).unwrap());
    Storage::close(&db).await;
}

#[tokio::test]
async fn committed_write_is_durable_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let mut tx = db.write_tx().await.unwrap();
    chats::ensure_chat(
        &mut tx,
        -100,
        ChatKind::Group,
        None,
        &ChatDefaults::default(),
        now(),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    db.close().await;
    let db = SqliteStorage::open(&path, OpenMode::Existing)
        .await
        .unwrap();
    let mut conn = db.conn().await.unwrap();
    assert!(chats::get_chat(&mut conn, -100).await.unwrap().is_some());
}

#[tokio::test]
async fn birthdays_round_trip_through_a_session() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    add_chat(&mut session, CHAT).await;
    let id = session
        .create_birthday(
            CHAT,
            Some(USER),
            &new_birthday("Test"),
            &Limits::default(),
            now(),
        )
        .await
        .unwrap();
    let record = session.get_birthday(CHAT, id).await.unwrap().unwrap();
    assert_eq!(record.name.as_str(), "Test");
    assert_eq!((record.day, record.month), (Some(14), Some(3)));
    assert_eq!(session.count_birthdays(CHAT).await.unwrap(), 1);
    assert_eq!(session.count_ok_birthdays(CHAT).await.unwrap(), 1);
    assert_eq!(session.count_needs_review_birthdays(CHAT).await.unwrap(), 0);
    let page = session
        .list_birthdays_page(CHAT, date("2026-03-01"), 0, 10)
        .await
        .unwrap();
    assert_eq!(page.len(), 1);
    let due = session.list_birthdays_due_on(CHAT, 3, 14).await.unwrap();
    assert_eq!(due.len(), 1);
    let found = session.search_birthdays(CHAT, "tes", 10, 0).await.unwrap();
    assert_eq!(found.len(), 1);
    session
        .delete_birthday(CHAT, id, Some(USER), now())
        .await
        .unwrap();
    assert!(session.get_birthday(CHAT, id).await.unwrap().is_none());
    // Creation and deletion are journalled in the same receiver.
    let changes = session.list_changes_for_chat(CHAT, 10).await.unwrap();
    let actions: Vec<ChangeAction> = changes.iter().map(|entry| entry.action).collect();
    assert_eq!(actions, [ChangeAction::Delete, ChangeAction::Add]);
}

#[tokio::test]
async fn chats_round_trip_and_removed_chats_are_deleted() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    add_chat(&mut session, CHAT).await;
    add_chat(&mut session, CHAT - 1).await;
    let chat = session.get_chat(CHAT).await.unwrap().unwrap();
    assert_eq!(chat.chat_id, CHAT);
    session
        .set_chat_timezone(CHAT, chrono_tz::Asia::Tokyo, now())
        .await
        .unwrap();
    session
        .set_chat_notify_offset(CHAT, 3, true, now())
        .await
        .unwrap();
    let chat = session.get_chat(CHAT).await.unwrap().unwrap();
    assert_eq!(chat.timezone, chrono_tz::Asia::Tokyo);
    let offsets = session.get_chat_notify_offsets(CHAT).await.unwrap();
    assert!(offsets.contains(&3), "{offsets:?}");

    let removed_at = now() - TimeDelta::days(40);
    session
        .set_chat_status(
            CHAT,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            removed_at,
        )
        .await
        .unwrap();
    // Recently removed chats are kept.
    session
        .set_chat_status(
            CHAT - 1,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            now(),
        )
        .await
        .unwrap();
    let removed = session
        .delete_removed_chats(now() - TimeDelta::days(30))
        .await
        .unwrap();
    assert_eq!(
        removed,
        [RemovedChat {
            chat_id: CHAT,
            status: "bot_removed".to_owned(),
        }]
    );
    assert!(session.get_chat(CHAT).await.unwrap().is_none());
    assert!(session.get_chat(CHAT - 1).await.unwrap().is_some());
}

#[tokio::test]
async fn deliveries_round_trip_and_feed_the_stats() {
    let db = db().await;
    let mut tx = db.begin().await.unwrap();
    add_chat(&mut tx, CHAT).await;
    let birthday_id = tx
        .insert_birthday(CHAT, &new_birthday("Test"), now())
        .await
        .unwrap();
    let due_at = now() - TimeDelta::minutes(5);
    let items = [NewItem {
        birthday_id,
        occurrence_date: date("2026-03-14"),
        days_before: 0,
    }];
    let outcome = tx
        .create_sending_delivery(CHAT, date("2026-03-14"), due_at, &items, now())
        .await
        .unwrap();
    let CreateOutcome::Created { delivery_id, .. } = outcome else {
        panic!("a delivery must be created: {outcome:?}");
    };
    let taken = tx
        .list_taken_birthday_ids(CHAT, date("2026-03-14"), 0)
        .await
        .unwrap();
    assert_eq!(taken, [birthday_id]);
    assert_eq!(tx.list_delivery_items(delivery_id).await.unwrap().len(), 1);
    tx.mark_delivery_sent(delivery_id, now()).await.unwrap();
    let delivery = tx.get_delivery(delivery_id).await.unwrap().unwrap();
    assert_eq!(delivery.sent_at, Some(now().timestamp()));
    tx.commit().await.unwrap();

    let mut session = db.session().await.unwrap();
    let since = now() - TimeDelta::hours(1);
    let counts = session.count_deliveries_since(since, since).await.unwrap();
    assert_eq!(
        counts,
        DeliveryCounts {
            sent: 1,
            retry: 0,
            failed: 0,
            catch_up: 0,
        }
    );
    // Due before the start: a catch-up delivery without a lag sample.
    let counts = session.count_deliveries_since(since, now()).await.unwrap();
    assert_eq!(counts.catch_up, 1);
    assert!(session
        .list_delivery_lags_since(since, now())
        .await
        .unwrap()
        .is_empty());
    let lags = session
        .list_delivery_lags_since(since, since)
        .await
        .unwrap();
    assert_eq!(lags, [300]);
    let window = session
        .count_deliveries_in_window(since, now(), since, TimeDelta::minutes(1), "chat_gone")
        .await
        .unwrap();
    assert_eq!(
        window,
        DeliveryWindowCounts {
            failed: 0,
            failed_chat_gone: 0,
            sent: 1,
            late: 1,
        }
    );
}

#[tokio::test]
async fn dialogs_round_trip() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    add_chat(&mut session, CHAT).await;
    let row = DialogRow {
        chat_id: CHAT,
        user_id: USER,
        kind: "add".to_owned(),
        step: "name".to_owned(),
        payload: testdata!("storage_sqlite/dialog_payload.json")
            .trim_end()
            .to_owned(),
        nonce: "ABCDEFGH".to_owned(),
        prompt_message_id: None,
        expires_at: (now() + TimeDelta::minutes(10)).timestamp(),
    };
    session.upsert_dialog(&row).await.unwrap();
    assert!(session
        .set_dialog_prompt(CHAT, USER, "ABCDEFGH", 7, now())
        .await
        .unwrap());
    let stored = session.get_dialog(CHAT, USER).await.unwrap().unwrap();
    assert_eq!(stored.payload, row.payload);
    assert_eq!(stored.prompt_message_id, Some(7));
    let taken = session
        .take_dialog(CHAT, USER, "ABCDEFGH", now())
        .await
        .unwrap();
    assert!(taken.is_some());
    assert!(session.delete_dialog(CHAT, USER).await.unwrap().is_none());
    assert_eq!(
        session
            .delete_expired_dialogs(now() + TimeDelta::hours(1))
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn meta_round_trip() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    session
        .set_meta(MetaKey::LastBackupError, "disk_full")
        .await
        .unwrap();
    assert_eq!(
        session
            .get_meta(MetaKey::LastBackupError)
            .await
            .unwrap()
            .as_deref(),
        Some("disk_full")
    );
    assert!(session.delete_meta(MetaKey::LastBackupError).await.unwrap());
    session
        .set_meta_time(MetaKey::LastTickAt, now())
        .await
        .unwrap();
    assert_eq!(
        session.get_meta_time(MetaKey::LastTickAt).await.unwrap(),
        Some(now())
    );
}

#[tokio::test]
async fn change_log_round_trip() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    add_chat(&mut session, CHAT).await;
    let old = now() - TimeDelta::days(100);
    session
        .record_change(CHAT, Some(USER), ChangeAction::Settings, None, old)
        .await
        .unwrap();
    session
        .record_change(CHAT, None, ChangeAction::Notifications, None, now())
        .await
        .unwrap();
    assert_eq!(
        session.list_changes_for_chat(CHAT, 10).await.unwrap().len(),
        2
    );
    let removed = session
        .delete_changes_older_than(now() - TimeDelta::days(90))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let left = session.list_changes_for_chat(CHAT, 10).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].action, ChangeAction::Notifications);
}

#[tokio::test]
async fn stats_count_chats_and_birthdays() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    assert_eq!(
        session.count_chats_by_status().await.unwrap(),
        ChatStatusCounts {
            active: 0,
            disabled: 0,
            bot_removed: 0,
            migrated: 0,
        }
    );
    add_chat(&mut session, CHAT).await;
    add_chat(&mut session, CHAT - 1).await;
    session
        .set_chat_notifications_enabled(CHAT, true, now())
        .await
        .unwrap();
    session
        .set_chat_status(
            CHAT - 1,
            ChatStatus::BotRemoved,
            Some("kicked"),
            None,
            now(),
        )
        .await
        .unwrap();
    session
        .insert_birthday(CHAT, &new_birthday("Test"), now())
        .await
        .unwrap();
    assert_eq!(
        session.count_chats_by_status().await.unwrap(),
        ChatStatusCounts {
            active: 1,
            disabled: 0,
            bot_removed: 1,
            migrated: 0,
        }
    );
    assert_eq!(
        session.count_birthday_totals().await.unwrap(),
        BirthdayTotals {
            total: 1,
            needs_review: 0,
        }
    );
}

#[tokio::test]
async fn committed_transaction_is_visible() {
    let db = db().await;
    let mut tx = db.begin().await.unwrap();
    add_chat(&mut tx, CHAT).await;
    tx.commit().await.unwrap();
    let mut session = db.session().await.unwrap();
    assert!(session.get_chat(CHAT).await.unwrap().is_some());
}

#[tokio::test]
async fn dropped_transaction_rolls_back() {
    let db = db().await;
    let mut tx = db.begin().await.unwrap();
    add_chat(&mut tx, CHAT).await;
    drop(tx);
    let mut session = db.session().await.unwrap();
    assert!(session.get_chat(CHAT).await.unwrap().is_none());
}

#[tokio::test]
async fn explicit_rollback_discards_the_writes() {
    let db = db().await;
    let mut tx = db.begin().await.unwrap();
    add_chat(&mut tx, CHAT).await;
    tx.rollback().await.unwrap();
    let mut session = db.session().await.unwrap();
    assert!(session.get_chat(CHAT).await.unwrap().is_none());
}

#[tokio::test]
async fn read_transaction_sees_one_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path()).await;
    let mut read = db.begin_read().await.unwrap();
    // The first read starts the snapshot.
    assert!(read.get_chat(CHAT).await.unwrap().is_none());

    let mut tx = db.begin().await.unwrap();
    add_chat(&mut tx, CHAT).await;
    tx.commit().await.unwrap();

    assert!(
        read.get_chat(CHAT).await.unwrap().is_none(),
        "a write committed later must not be seen"
    );
    read.commit().await.unwrap();
    let mut session = db.session().await.unwrap();
    assert!(session.get_chat(CHAT).await.unwrap().is_some());
    drop(session);
    Storage::close(&db).await;
}

#[tokio::test]
async fn snapshot_is_a_consistent_copy() {
    let dir = tempfile::tempdir().unwrap();
    let db = file_db(dir.path()).await;
    let mut session = db.session().await.unwrap();
    add_chat(&mut session, CHAT).await;
    drop(session);
    let copy = dir.path().join("copy.sqlite");
    db.snapshot_to(&copy).await.unwrap();
    Storage::close(&db).await;

    let restored = SqliteStorage::open(&copy, OpenMode::Existing)
        .await
        .unwrap();
    let mut session = restored.session().await.unwrap();
    assert!(session.get_chat(CHAT).await.unwrap().is_some());
    drop(session);
    assert_eq!(restored.check_integrity().await.unwrap(), Integrity::Ok);
    Storage::close(&restored).await;
}

#[tokio::test]
async fn backend_error_stays_reachable_as_source() {
    let db = db().await;
    let mut session = db.session().await.unwrap();
    // A record in a chat without a row violates the foreign key.
    let error = session
        .insert_birthday(CHAT, &new_birthday("Test"), now())
        .await
        .unwrap_err();
    assert_eq!(error.context(), "storage.constraint.foreign_key");
    assert_eq!(error.to_string(), "foreign_key constraint violated");
    let source = error.source().expect("the backend error is kept");
    assert!(source.downcast_ref::<sqlx::Error>().is_some());
}

/// Skipped when `python3` is not installed.
#[tokio::test]
async fn rows_of_v1_import_script_are_readable() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.sqlite");
    let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    db.close_and_flush().await.unwrap();

    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = std::process::Command::new("python3")
        .arg(root.join("scripts/import-v1.py"))
        .arg("--db")
        .arg(&path)
        .arg("--file")
        .arg(root.join("testdata/import_v1/review.json"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let db = SqliteStorage::open(&path, OpenMode::Existing)
        .await
        .unwrap();
    assert!(db.pending_migrations().await.unwrap().is_empty());
    let mut conn = db.conn().await.unwrap();
    let chat = chats::get_chat(&mut conn, 201).await.unwrap().unwrap();
    assert_eq!(chat.kind, ChatKind::Private);
    assert_eq!(chat.status, ChatStatus::Active);
    assert_eq!(chat.origin, ChatOrigin::Legacy);
    assert!(chat.is_notifications_on());
    assert_eq!(chat.timezone, chrono_tz::Europe::Moscow);
    assert_eq!(chat.notify_minute, 600);
    assert!(chat.last_processed_date.is_some());
    assert_eq!(chats::notify_offsets(&mut conn, 201).await.unwrap(), [0]);

    let ok = birthdays::list_page(&mut conn, 201, date("2026-01-01"), 0, 10)
        .await
        .unwrap();
    assert_eq!(ok.len(), 2);
    for record in &ok {
        assert_eq!(record.source, BirthdaySource::Legacy);
        assert_eq!(record.date_set_at, 0);
        assert!(record.day_month().is_some());
    }
    let review = birthdays::list_needs_review(&mut conn, 201, 0, 10)
        .await
        .unwrap();
    let mut reasons: Vec<_> = review
        .iter()
        .filter_map(|r| r.review_reason.as_deref())
        .collect();
    reasons.sort_unstable();
    assert_eq!(reasons, ["date_invalid", "name_charset", "name_empty"]);
}
