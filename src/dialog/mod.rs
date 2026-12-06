//! Input dialogs: per-`(chat, user)` state between the updates of one operation.
//!
//! One dialog per key ([`start`] replaces it, with a new nonce); a TTL extended on each
//! step; input only from the initiator (in a group, as a reply to the prompt);
//! confirmations must match the nonce and are single-use ([`consume`]).
//! Payloads may hold personal data, so `Debug` hides them and nothing is logged.

mod codec;
mod confirm;
mod error;
mod input;
mod key;
mod state;
mod store;

pub use confirm::{resolve_confirmation, ConfirmRequest, RejectReason, StepRequirement};
pub use error::DialogError;
pub use input::{classify_input, InputContext, InputDecision};
pub use key::{DialogKey, DialogTtl};
pub use state::{AddDraft, AddStep, Dialog, DialogKind, ImportRow, InputExpectation};
pub use store::{
    advance, cancel, consume, finish, load, set_prompt, start, ActiveDialog, CancelOutcome, Lookup,
};

/// User id of `GroupAnonymousBot` (sender of anonymous admin messages) as stored in
/// `dialogs.user_id`.
#[allow(clippy::cast_possible_wrap)]
pub const GROUP_ANONYMOUS_BOT_ID: i64 = crate::auth::actor::GROUP_ANONYMOUS_BOT.0 as i64;

#[cfg(test)]
mod tests;
