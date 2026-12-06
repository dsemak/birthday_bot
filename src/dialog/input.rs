//! Routing of a text or document message to its author's dialog (a pure decision).

use teloxide::types::MessageId;

use super::store::Lookup;

/// Where a text or document arrived (input of [`classify_input`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputContext {
    /// `true` in a private chat.
    pub private_chat: bool,
    /// Message the input replies to, if any.
    pub reply_to_message_id: Option<MessageId>,
}

/// What to do with a message from the author of `lookup`'s key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDecision {
    /// Pass the input to the dialog's step.
    Accept,
    /// Answer "input time expired" and [`finish`](super::store::finish) the dialog.
    Expired,
    /// Not dialog input: stay silent so the bot ignores group chatter.
    Ignore,
}

/// Decides whether a message is input for its author's dialog.
///
/// `lookup` must be the dialog of the message author's key. In a group the message
/// must reply to the current prompt; anything else is ignored, even for an expired dialog.
pub fn classify_input(lookup: &Lookup, context: InputContext) -> InputDecision {
    let replies_to =
        |prompt: Option<MessageId>| prompt.is_some() && context.reply_to_message_id == prompt;
    match lookup {
        Lookup::None => InputDecision::Ignore,
        Lookup::Active(dialog) => {
            if context.private_chat || replies_to(dialog.prompt_message_id) {
                InputDecision::Accept
            } else {
                InputDecision::Ignore
            }
        }
        Lookup::Expired(expired) => {
            if context.private_chat || replies_to(expired.prompt_message_id) {
                InputDecision::Expired
            } else {
                InputDecision::Ignore
            }
        }
    }
}
