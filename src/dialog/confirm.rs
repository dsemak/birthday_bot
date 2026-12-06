//! Matching of a button press with the dialog it confirms.
//!
//! A press is checked against the presser's own dialog first and then
//! against the shared dialog of the chat's anonymous admins, which the
//! caller may accept only after a role check.

use chrono::{DateTime, Utc};

use crate::storage::DialogRepository;
use crate::telegram::Nonce;

use super::error::DialogError;
use super::key::DialogKey;
use super::state::{AddStep, Dialog, DialogKind};
use super::store::{load, ActiveDialog, Lookup};
use super::GROUP_ANONYMOUS_BOT_ID;

/// Step a dialog must be at for a button press to match it.
///
/// Only the add wizard has several steps; other kinds use [`StepRequirement::Any`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepRequirement {
    /// Any step (kinds with a single step).
    Any,
    /// Exactly this add-wizard step.
    Exactly(AddStep),
    /// Any optional add-wizard step (`v1:add:skip` does not carry the step it skips).
    Optional,
}

impl StepRequirement {
    /// Returns `true` if `dialog` is at a step this requirement accepts.
    pub fn matches(self, dialog: &Dialog) -> bool {
        match (self, dialog) {
            (Self::Any, _) => true,
            (Self::Exactly(expected), Dialog::Add(step, _)) => expected == *step,
            (Self::Optional, Dialog::Add(step, _)) => step.is_optional(),
            (Self::Exactly(_) | Self::Optional, _) => false,
        }
    }
}

/// A button press to match with a dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfirmRequest<'a> {
    /// Kind the button belongs to.
    pub kind: DialogKind,
    /// Step the dialog must be at. `v1:add:*` buttons carry no nonce, so the
    /// step is what tells a current "Save" from a stale one.
    pub step: StepRequirement,
    /// Nonce carried by the button, if its format has one.
    pub nonce: Option<&'a Nonce>,
    /// Record id carried by the button, if any (`v1:dely:<id>:<nonce>`).
    pub birthday_id: Option<i64>,
}

/// Why a button press was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// No dialog for the presser or the anonymous admins.
    NoDialog,
    /// The dialog expired.
    Expired,
    /// Another kind, or a step the button does not accept (stale button).
    WrongKind,
    /// The nonce is missing or differs (another dialog).
    NonceMismatch,
    /// The record id differs from the dialog's.
    WrongTarget,
    /// The dialog belongs to anonymous admins and the presser is not an admin.
    NotAdmin,
}

impl RejectReason {
    /// Stable code for logs.
    pub const fn code(self) -> &'static str {
        match self {
            Self::NoDialog => "no_dialog",
            Self::Expired => "expired",
            Self::WrongKind => "wrong_kind",
            Self::NonceMismatch => "nonce_mismatch",
            Self::WrongTarget => "wrong_target",
            Self::NotAdmin => "not_admin",
        }
    }
}

/// Result of [`match_confirmation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmMatch {
    /// The press matches the presser's own dialog.
    Own(ActiveDialog),
    /// The press matches the anonymous admins' dialog; accept it only after
    /// [`ConfirmMatch::require_admin`].
    AnonymousAdmin(ActiveDialog),
    /// The press is rejected.
    Rejected(RejectReason),
}

impl ConfirmMatch {
    /// Returns `true` if the presser's admin role must be checked before accepting.
    pub const fn needs_admin_check(&self) -> bool {
        matches!(self, Self::AnonymousAdmin(_))
    }

    /// Final decision once the presser's role is known.
    ///
    /// `presser_is_admin` is ignored for [`ConfirmMatch::Own`]; a failed role
    /// check must pass `false` (fail-closed).
    pub fn require_admin(self, presser_is_admin: bool) -> Result<ActiveDialog, RejectReason> {
        match self {
            Self::Own(dialog) => Ok(dialog),
            Self::AnonymousAdmin(dialog) if presser_is_admin => Ok(dialog),
            Self::AnonymousAdmin(_) => Err(RejectReason::NotAdmin),
            Self::Rejected(reason) => Err(reason),
        }
    }
}

fn check_candidate(lookup: &Lookup, request: &ConfirmRequest<'_>) -> Result<(), RejectReason> {
    let dialog = match lookup {
        Lookup::None => return Err(RejectReason::NoDialog),
        Lookup::Expired(_) => return Err(RejectReason::Expired),
        Lookup::Active(dialog) => dialog,
    };
    let is_expected_state =
        dialog.dialog.kind() == request.kind && request.step.matches(&dialog.dialog);
    if !is_expected_state {
        return Err(RejectReason::WrongKind);
    }
    match request.nonce {
        Some(nonce) if *nonce != dialog.nonce => return Err(RejectReason::NonceMismatch),
        None if request.kind.requires_nonce() => return Err(RejectReason::NonceMismatch),
        _ => {}
    }
    if let Some(id) = request.birthday_id {
        if dialog.dialog.birthday_id() != Some(id) {
            return Err(RejectReason::WrongTarget);
        }
    }
    Ok(())
}

/// Matches a press with the presser's dialog or, failing that, the anonymous admins' one.
///
/// If neither matches, the reason refers to the presser's own dialog when it has one.
fn match_confirmation(
    own: &Lookup,
    anonymous: Option<&Lookup>,
    request: &ConfirmRequest<'_>,
) -> ConfirmMatch {
    let own_result = check_candidate(own, request);
    if own_result.is_ok() {
        if let Lookup::Active(dialog) = own {
            return ConfirmMatch::Own(dialog.clone());
        }
    }
    if let Some(anon) = anonymous {
        if check_candidate(anon, request).is_ok() {
            if let Lookup::Active(dialog) = anon {
                return ConfirmMatch::AnonymousAdmin(dialog.clone());
            }
        }
    }
    match (own_result, anonymous) {
        (Err(RejectReason::NoDialog), Some(anon)) => match check_candidate(anon, request) {
            Err(reason) => ConfirmMatch::Rejected(reason),
            Ok(()) => ConfirmMatch::Rejected(RejectReason::NoDialog),
        },
        (Err(reason), _) => ConfirmMatch::Rejected(reason),
        (Ok(()), _) => ConfirmMatch::Rejected(RejectReason::NoDialog),
    }
}

/// Loads the presser's dialog (and, in a group, the anonymous admins') and matches the press.
///
/// The caller checks the role for [`ConfirmMatch::AnonymousAdmin`] and
/// [`consume`](super::store::consume)s the dialog in the mutation's transaction.
pub async fn resolve_confirmation(
    conn: &mut impl DialogRepository,
    chat_id: i64,
    presser_user_id: i64,
    group: bool,
    request: &ConfirmRequest<'_>,
    now: DateTime<Utc>,
) -> Result<ConfirmMatch, DialogError> {
    let own = load(conn, DialogKey::user(chat_id, presser_user_id), now).await?;
    let anonymous = if group && presser_user_id != GROUP_ANONYMOUS_BOT_ID {
        Some(load(conn, DialogKey::anonymous_admin(chat_id), now).await?)
    } else {
        None
    };
    Ok(match_confirmation(&own, anonymous.as_ref(), request))
}

#[cfg(test)]
mod tests {
    use crate::dialog::tests::group_db;
    use crate::dialog::AddDraft;
    use crate::storage::chats::ChatKind;
    use crate::storage::test_util::now;
    use crate::storage::Storage;

    use super::*;

    const GROUP: i64 = -100_777;
    const ADMIN_A: i64 = 101;

    #[test]
    fn step_requirement_matches_only_wizard_steps() {
        let add = |step| Dialog::Add(step, AddDraft::default());
        assert!(StepRequirement::Any.matches(&Dialog::ForgetConfirm));
        assert!(StepRequirement::Any.matches(&add(AddStep::Name)));
        for step in AddStep::ALL {
            assert_eq!(
                StepRequirement::Exactly(AddStep::Confirm).matches(&add(step)),
                step == AddStep::Confirm
            );
            assert_eq!(
                StepRequirement::Optional.matches(&add(step)),
                step.is_optional()
            );
        }
        assert!(!StepRequirement::Exactly(AddStep::Confirm).matches(&Dialog::ForgetConfirm));
        assert!(!StepRequirement::Optional.matches(&Dialog::ImportWait));
    }

    #[test]
    fn own_dialog_takes_precedence_and_reason_prefers_own() {
        let dialog = |user, d: Dialog, bits| {
            Lookup::Active(ActiveDialog {
                key: DialogKey::user(GROUP, user),
                dialog: d,
                nonce: Nonce::from_bits(bits),
                prompt_message_id: None,
                expires_at: now(),
            })
        };
        let anon = dialog(GROUP_ANONYMOUS_BOT_ID, Dialog::ForgetConfirm, 1);
        let own = dialog(ADMIN_A, Dialog::ForgetConfirm, 2);
        let n1 = Nonce::from_bits(1);
        let n2 = Nonce::from_bits(2);
        let req = |n| ConfirmRequest {
            kind: DialogKind::ForgetConfirm,
            step: StepRequirement::Any,
            nonce: Some(n),
            birthday_id: None,
        };
        assert!(matches!(
            match_confirmation(&own, Some(&anon), &req(&n2)),
            ConfirmMatch::Own(_)
        ));
        // Own dialog differs, anonymous matches: anonymous (needs admin check).
        assert!(matches!(
            match_confirmation(&own, Some(&anon), &req(&n1)),
            ConfirmMatch::AnonymousAdmin(_)
        ));
        let n3 = Nonce::from_bits(3);
        assert_eq!(
            match_confirmation(&own, Some(&anon), &req(&n3)),
            ConfirmMatch::Rejected(RejectReason::NonceMismatch)
        );
        assert_eq!(
            match_confirmation(&Lookup::None, Some(&Lookup::None), &req(&n3)),
            ConfirmMatch::Rejected(RejectReason::NoDialog)
        );
        assert_eq!(
            match_confirmation(&Lookup::None, Some(&anon), &req(&n3)),
            ConfirmMatch::Rejected(RejectReason::NonceMismatch)
        );
        // In a private chat there is no anonymous fallback.
        assert_eq!(
            match_confirmation(&Lookup::None, None, &req(&n1)),
            ConfirmMatch::Rejected(RejectReason::NoDialog)
        );
    }

    #[tokio::test]
    async fn private_chat_has_no_anonymous_fallback() {
        let user = 777;
        let db = group_db(ChatKind::Private, user).await;
        let mut conn = db.session().await.unwrap();
        let req = ConfirmRequest {
            kind: DialogKind::Add,
            step: StepRequirement::Exactly(AddStep::Confirm),
            nonce: None,
            birthday_id: None,
        };
        assert_eq!(
            resolve_confirmation(&mut conn, user, user, false, &req, now())
                .await
                .unwrap(),
            ConfirmMatch::Rejected(RejectReason::NoDialog)
        );
    }
}
