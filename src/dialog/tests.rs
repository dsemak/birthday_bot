//! Tests that span several dialog submodules (storage with input routing or
//! confirmation matching) and shared fixtures of the submodules' tests.

use chrono::TimeDelta;
use teloxide::types::MessageId;

use crate::storage::chats::{ChatDefaults, ChatKind};
use crate::storage::sqlite::{OpenMode, SqliteStorage};
use crate::storage::test_util::{db, now};
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::callback::EditField;
use crate::telegram::Nonce;

use super::codec::{edit_field_code, parse_edit_field};
use super::confirm::ConfirmMatch;
use super::store::{start_with_nonce, ExpiredDialog};
use super::*;

const GROUP: i64 = -100_777;
const ADMIN_A: i64 = 101;
const ADMIN_B: i64 = 102;
const MEMBER: i64 = 103;

fn ttl() -> DialogTtl {
    DialogTtl::default()
}

fn secs(n: i64) -> TimeDelta {
    TimeDelta::seconds(n)
}

fn draft() -> AddDraft {
    AddDraft {
        name: Some("Тестовый Персонаж".into()),
        day: Some(14),
        month: Some(3),
        year: None,
        username: None,
    }
}

/// Test database with a chat row for `chat_id`, so dialogs can be
/// started in it.
pub async fn group_db(kind: ChatKind, chat_id: i64) -> SqliteStorage {
    let db = db().await;
    let mut conn = db.session().await.unwrap();
    conn.ensure_chat(chat_id, kind, None, &ChatDefaults::default(), now())
        .await
        .unwrap();
    db
}

fn group_reply(to: Option<MessageId>) -> InputContext {
    InputContext {
        private_chat: false,
        reply_to_message_id: to,
    }
}

#[test]
fn anonymous_admin_id_matches_auth_constant() {
    assert_eq!(GROUP_ANONYMOUS_BOT_ID, 1_087_968_824);
    assert_eq!(
        u64::try_from(GROUP_ANONYMOUS_BOT_ID).unwrap(),
        crate::auth::actor::GROUP_ANONYMOUS_BOT.0
    );
}

#[test]
fn kind_and_step_codes_round_trip() {
    for kind in DialogKind::ALL {
        assert_eq!(DialogKind::parse(kind.as_str()), Some(kind));
    }
    for step in AddStep::ALL {
        assert_eq!(AddStep::parse(step.as_str()), Some(step));
    }
    for field in EditField::ALL {
        assert_eq!(parse_edit_field(edit_field_code(field)), Some(field));
    }
    assert_eq!(DialogKind::parse("Add"), None);
    assert_eq!(AddStep::parse(""), None);
}

#[tokio::test]
async fn reply_of_another_admin_does_not_touch_dialog() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key_a = DialogKey::user(GROUP, ADMIN_A);
    let mut a = start(
        &mut conn,
        key_a,
        Dialog::Add(AddStep::Name, AddDraft::default()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    set_prompt(&mut conn, &mut a, MessageId(500), now())
        .await
        .unwrap();
    // B replies to A's prompt: B's key has no dialog → ignored.
    let lookup_b = load(&mut conn, DialogKey::user(GROUP, ADMIN_B), now())
        .await
        .unwrap();
    assert_eq!(
        classify_input(&lookup_b, group_reply(Some(MessageId(500)))),
        InputDecision::Ignore
    );
    // B has a dialog of their own with another prompt: still ignored.
    let mut b = start(
        &mut conn,
        DialogKey::user(GROUP, ADMIN_B),
        Dialog::SettingsTz,
        ttl(),
        now(),
    )
    .await
    .unwrap();
    set_prompt(&mut conn, &mut b, MessageId(600), now())
        .await
        .unwrap();
    let lookup_b = load(&mut conn, DialogKey::user(GROUP, ADMIN_B), now())
        .await
        .unwrap();
    assert_eq!(
        classify_input(&lookup_b, group_reply(Some(MessageId(500)))),
        InputDecision::Ignore
    );
    // A's dialog is unchanged.
    assert_eq!(
        load(&mut conn, key_a, now()).await.unwrap(),
        Lookup::Active(a)
    );
}

#[tokio::test]
async fn group_input_must_reply_to_current_prompt() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(GROUP, ADMIN_A);
    let mut dialog = start(
        &mut conn,
        key,
        Dialog::Add(AddStep::Name, AddDraft::default()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    // No prompt stored yet: nothing is accepted in a group.
    let lookup = load(&mut conn, key, now()).await.unwrap();
    assert_eq!(
        classify_input(&lookup, group_reply(None)),
        InputDecision::Ignore
    );
    set_prompt(&mut conn, &mut dialog, MessageId(10), now())
        .await
        .unwrap();
    let lookup = load(&mut conn, key, now()).await.unwrap();
    assert_eq!(
        classify_input(&lookup, group_reply(None)),
        InputDecision::Ignore
    );
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(11)))),
        InputDecision::Ignore
    );
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(10)))),
        InputDecision::Accept
    );
    // The next step has a new prompt; replies to the old one are ignored.
    let next = advance(
        &mut conn,
        &dialog,
        Dialog::Add(AddStep::Date, draft()),
        Some(MessageId(12)),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(next.nonce, dialog.nonce);
    let lookup = load(&mut conn, key, now()).await.unwrap();
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(10)))),
        InputDecision::Ignore
    );
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(12)))),
        InputDecision::Accept
    );
}

#[tokio::test]
async fn private_chat_accepts_any_text_of_initiator() {
    let user = 555;
    let db = group_db(ChatKind::Private, user).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(user, user);
    start(&mut conn, key, Dialog::SettingsTime, ttl(), now())
        .await
        .unwrap();
    let lookup = load(&mut conn, key, now()).await.unwrap();
    let private = InputContext {
        private_chat: true,
        reply_to_message_id: None,
    };
    assert_eq!(classify_input(&lookup, private), InputDecision::Accept);
    assert_eq!(
        classify_input(&Lookup::None, private),
        InputDecision::Ignore
    );
}

#[tokio::test]
async fn reply_after_ttl_is_expired_and_saves_nothing() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(GROUP, ADMIN_A);
    let mut dialog = start(
        &mut conn,
        key,
        Dialog::Add(AddStep::Name, AddDraft::default()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    set_prompt(&mut conn, &mut dialog, MessageId(77), now())
        .await
        .unwrap();
    let late = now() + TimeDelta::minutes(10) + secs(1);
    let lookup = load(&mut conn, key, late).await.unwrap();
    assert_eq!(
        lookup,
        Lookup::Expired(ExpiredDialog {
            kind: DialogKind::Add,
            prompt_message_id: Some(MessageId(77)),
        })
    );
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(77)))),
        InputDecision::Expired
    );
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(1)))),
        InputDecision::Ignore
    );
    // The step cannot be written after expiry.
    assert!(matches!(
        advance(
            &mut conn,
            &dialog,
            Dialog::Add(AddStep::Date, draft()),
            None,
            ttl(),
            late
        )
        .await,
        Err(DialogError::Gone)
    ));
    assert!(finish(&mut conn, key).await.unwrap());
    assert_eq!(load(&mut conn, key, late).await.unwrap(), Lookup::None);
    // The in-memory pool has one connection: return it first.
    drop(conn);
    let birthdays: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM birthdays")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(birthdays, 0);
}

#[tokio::test]
async fn active_dialog_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bot.db");
    let key = DialogKey::user(GROUP, ADMIN_A);
    let started = {
        let db = SqliteStorage::open(&path, OpenMode::CreateIfMissing)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            GROUP,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let mut dialog = start(
            &mut tx,
            key,
            Dialog::Add(AddStep::Year, draft()),
            ttl(),
            now(),
        )
        .await
        .unwrap();
        set_prompt(&mut tx, &mut dialog, MessageId(9), now())
            .await
            .unwrap();
        Transaction::commit(tx).await.unwrap();
        db.close().await;
        dialog
    };
    let db = SqliteStorage::open(&path, OpenMode::Existing)
        .await
        .unwrap();
    let mut conn = db.session().await.unwrap();
    let later = now() + TimeDelta::minutes(5);
    let lookup = load(&mut conn, key, later).await.unwrap();
    assert_eq!(lookup, Lookup::Active(started.clone()));
    assert_eq!(
        classify_input(&lookup, group_reply(Some(MessageId(9)))),
        InputDecision::Accept
    );
    advance(
        &mut conn,
        &started,
        Dialog::Add(AddStep::Username, draft()),
        None,
        ttl(),
        later,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn anonymous_admin_dialog_confirmed_by_real_admin_only() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let anon = DialogKey::anonymous_admin(GROUP);
    assert_eq!(anon.user_id, GROUP_ANONYMOUS_BOT_ID);
    start(
        &mut conn,
        anon,
        Dialog::Add(AddStep::Confirm, draft()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    let save = ConfirmRequest {
        kind: DialogKind::Add,
        step: StepRequirement::Exactly(AddStep::Confirm),
        nonce: None,
        birthday_id: None,
    };
    // A real admin presses "Save".
    let by_admin = resolve_confirmation(&mut conn, GROUP, ADMIN_B, true, &save, now())
        .await
        .unwrap();
    assert!(by_admin.needs_admin_check());
    assert_eq!(
        by_admin.clone().require_admin(false),
        Err(RejectReason::NotAdmin)
    );
    let accepted = by_admin.require_admin(true).unwrap();
    assert_eq!(accepted.key, anon);
    // A member presses the same button: rejected (role check says member).
    let by_member = resolve_confirmation(&mut conn, GROUP, MEMBER, true, &save, now())
        .await
        .unwrap();
    assert_eq!(by_member.require_admin(false), Err(RejectReason::NotAdmin));
    // Accepting consumes the dialog exactly once.
    consume(&mut conn, &accepted, now()).await.unwrap();
    assert!(matches!(
        consume(&mut conn, &accepted, now()).await,
        Err(DialogError::Gone)
    ));
    let again = resolve_confirmation(&mut conn, GROUP, ADMIN_B, true, &save, now())
        .await
        .unwrap();
    assert_eq!(again, ConfirmMatch::Rejected(RejectReason::NoDialog));
}

#[tokio::test]
async fn own_wizard_on_other_step_falls_back_to_anonymous() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let anon = DialogKey::anonymous_admin(GROUP);
    // B has their own wizard at the Name step...
    start(
        &mut conn,
        DialogKey::user(GROUP, ADMIN_B),
        Dialog::Add(AddStep::Name, AddDraft::default()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    // ...and the anonymous admin's wizard shows its confirmation card.
    start(
        &mut conn,
        anon,
        Dialog::Add(AddStep::Confirm, draft()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    let save = ConfirmRequest {
        kind: DialogKind::Add,
        step: StepRequirement::Exactly(AddStep::Confirm),
        nonce: None,
        birthday_id: None,
    };
    let pressed = resolve_confirmation(&mut conn, GROUP, ADMIN_B, true, &save, now())
        .await
        .unwrap();
    assert!(
        matches!(&pressed, ConfirmMatch::AnonymousAdmin(d) if d.key == anon),
        "{pressed:?}"
    );
    assert_eq!(pressed.require_admin(true).unwrap().key, anon);
}

#[tokio::test]
async fn stale_add_save_after_wizard_restart_is_rejected() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(GROUP, ADMIN_A);
    start(
        &mut conn,
        key,
        Dialog::Add(AddStep::Confirm, draft()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    // The wizard is restarted: the old card's "Save" is now stale.
    start(
        &mut conn,
        key,
        Dialog::Add(AddStep::Name, AddDraft::default()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    let req = |step| ConfirmRequest {
        kind: DialogKind::Add,
        step,
        nonce: None,
        birthday_id: None,
    };
    let save = req(StepRequirement::Exactly(AddStep::Confirm));
    assert_eq!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_A, true, &save, now())
            .await
            .unwrap(),
        ConfirmMatch::Rejected(RejectReason::WrongKind)
    );
    // "Skip" is accepted only at an optional step.
    let skip = req(StepRequirement::Optional);
    assert_eq!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_A, true, &skip, now())
            .await
            .unwrap(),
        ConfirmMatch::Rejected(RejectReason::WrongKind)
    );
    start(
        &mut conn,
        key,
        Dialog::Add(AddStep::Year, draft()),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    assert!(matches!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_A, true, &skip, now())
            .await
            .unwrap(),
        ConfirmMatch::Own(_)
    ));
}

#[tokio::test]
async fn anonymous_forget_confirmed_by_real_admin_with_nonce() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let anon = DialogKey::anonymous_admin(GROUP);
    let started = start_with_nonce(
        &mut conn,
        anon,
        Dialog::ForgetConfirm,
        Nonce::from_bits(0x0a_bcde_f012),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    let other = Nonce::from_bits(0x0a_bcde_f013);
    let req = |nonce| ConfirmRequest {
        kind: DialogKind::ForgetConfirm,
        step: StepRequirement::Any,
        nonce: Some(nonce),
        birthday_id: None,
    };
    // A member with the right nonce: the role check refuses.
    let by_member =
        resolve_confirmation(&mut conn, GROUP, MEMBER, true, &req(&started.nonce), now())
            .await
            .unwrap();
    assert!(by_member.needs_admin_check());
    assert_eq!(by_member.require_admin(false), Err(RejectReason::NotAdmin));
    // A real admin with a foreign nonce: rejected before any role check.
    assert_eq!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_B, true, &req(&other), now())
            .await
            .unwrap(),
        ConfirmMatch::Rejected(RejectReason::NonceMismatch)
    );
    // A real admin with the right nonce: accepted after the role check.
    let by_admin =
        resolve_confirmation(&mut conn, GROUP, ADMIN_B, true, &req(&started.nonce), now())
            .await
            .unwrap();
    assert!(matches!(by_admin, ConfirmMatch::AnonymousAdmin(_)));
    let accepted = by_admin.require_admin(true).unwrap();
    assert_eq!(accepted.key, anon);
    consume(&mut conn, &accepted, now()).await.unwrap();
    assert!(matches!(
        consume(&mut conn, &accepted, now()).await,
        Err(DialogError::Gone)
    ));
}

#[tokio::test]
async fn confirmation_requires_nonce_kind_and_target() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(GROUP, ADMIN_A);
    let nonce = Nonce::from_bits(0x12_3456_789a);
    let other = Nonce::from_bits(0x00_0000_0001);
    start_with_nonce(
        &mut conn,
        key,
        Dialog::DeleteConfirm { birthday_id: 7 },
        nonce,
        ttl(),
        now(),
    )
    .await
    .unwrap();
    let req = |kind, nonce, birthday_id| ConfirmRequest {
        kind,
        step: StepRequirement::Any,
        nonce,
        birthday_id,
    };
    let check = |m: ConfirmMatch| m.require_admin(false).map(|d| d.key);
    let mut run = async |r: ConfirmRequest<'_>, presser: i64| {
        check(
            resolve_confirmation(&mut conn, GROUP, presser, true, &r, now())
                .await
                .unwrap(),
        )
    };
    assert_eq!(
        run(
            req(DialogKind::DeleteConfirm, Some(&nonce), Some(7)),
            ADMIN_A
        )
        .await,
        Ok(key)
    );
    assert_eq!(
        run(
            req(DialogKind::DeleteConfirm, Some(&other), Some(7)),
            ADMIN_A
        )
        .await,
        Err(RejectReason::NonceMismatch)
    );
    assert_eq!(
        run(req(DialogKind::DeleteConfirm, None, Some(7)), ADMIN_A).await,
        Err(RejectReason::NonceMismatch)
    );
    assert_eq!(
        run(
            req(DialogKind::DeleteConfirm, Some(&nonce), Some(8)),
            ADMIN_A
        )
        .await,
        Err(RejectReason::WrongTarget)
    );
    assert_eq!(
        run(req(DialogKind::ForgetConfirm, Some(&nonce), None), ADMIN_A).await,
        Err(RejectReason::WrongKind)
    );
    // Another admin pressing A's button: no own dialog, no anonymous one.
    assert_eq!(
        run(
            req(DialogKind::DeleteConfirm, Some(&nonce), Some(7)),
            ADMIN_B
        )
        .await,
        Err(RejectReason::NoDialog)
    );
}

#[tokio::test]
async fn stale_button_after_expiry_or_replacement_is_rejected() {
    let db = group_db(ChatKind::Supergroup, GROUP).await;
    let mut conn = db.session().await.unwrap();
    let key = DialogKey::user(GROUP, ADMIN_A);
    let first = start(&mut conn, key, Dialog::ForgetConfirm, ttl(), now())
        .await
        .unwrap();
    let req = ConfirmRequest {
        kind: DialogKind::ForgetConfirm,
        step: StepRequirement::Any,
        nonce: Some(&first.nonce),
        birthday_id: None,
    };
    let late = now() + TimeDelta::minutes(11);
    assert_eq!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_A, true, &req, late)
            .await
            .unwrap(),
        ConfirmMatch::Rejected(RejectReason::Expired)
    );
    assert!(matches!(
        consume(&mut conn, &first, late).await,
        Err(DialogError::Gone)
    ));
    start_with_nonce(
        &mut conn,
        key,
        Dialog::ForgetConfirm,
        Nonce::from_bits(0xdead_beef),
        ttl(),
        now(),
    )
    .await
    .unwrap();
    assert_eq!(
        resolve_confirmation(&mut conn, GROUP, ADMIN_A, true, &req, now())
            .await
            .unwrap(),
        ConfirmMatch::Rejected(RejectReason::NonceMismatch)
    );
}
