//! Who acts and where: [`Actor`] and [`ChatKind`] from Telegram updates.
//!
//! A message with `sender_chat` is an anonymous admin (same chat) or a foreign channel;
//! a callback is always `query.from`, since anonymity applies only to messages.
//! A missing field maps to a denying actor.

use teloxide::types::{
    CallbackQuery, Chat, ChatId, ChatKind as TgChatKind, Message, PublicChatKind, User, UserId,
};

use crate::storage::chats::ChatKind as StoredChatKind;

use super::{Actor, ChatKind};

/// Id of `GroupAnonymousBot`, the `from` of messages by an anonymous group admin.
pub const GROUP_ANONYMOUS_BOT: UserId = UserId(1_087_968_824);

/// Maps a Telegram chat to the policy's [`ChatKind`] (exhaustive on purpose).
pub fn chat_kind(chat: &Chat) -> ChatKind {
    match &chat.kind {
        TgChatKind::Private(_) => ChatKind::Private,
        TgChatKind::Public(public) => match &public.kind {
            PublicChatKind::Group => ChatKind::Group,
            PublicChatKind::Supergroup(_) => ChatKind::Supergroup,
            PublicChatKind::Channel(_) => ChatKind::Channel,
        },
    }
}

impl From<StoredChatKind> for ChatKind {
    fn from(kind: StoredChatKind) -> Self {
        match kind {
            StoredChatKind::Private => Self::Private,
            StoredChatKind::Group => Self::Group,
            StoredChatKind::Supergroup => Self::Supergroup,
            StoredChatKind::Channel => Self::Channel,
        }
    }
}

impl From<ChatKind> for StoredChatKind {
    fn from(kind: ChatKind) -> Self {
        match kind {
            ChatKind::Private => Self::Private,
            ChatKind::Group => Self::Group,
            ChatKind::Supergroup => Self::Supergroup,
            ChatKind::Channel => Self::Channel,
        }
    }
}

/// Determines the actor of a message.
pub fn actor_from_message(message: &Message) -> Actor {
    if let Some(sender_chat) = &message.sender_chat {
        return if sender_chat.id == message.chat.id {
            Actor::AnonymousAdmin
        } else {
            Actor::ForeignChannel
        };
    }
    match &message.from {
        Some(user) => actor_from_user(user),
        None => Actor::Unknown,
    }
}

/// Determines the actor of a callback query: `query.from` unless it is a service account.
pub fn actor_from_callback(query: &CallbackQuery) -> Actor {
    actor_from_user(&query.from)
}

/// The chat of the callback's message, or `None` for an inline-mode callback.
///
/// Records touched by the callback must belong to this chat.
pub fn callback_chat(query: &CallbackQuery) -> Option<(ChatId, ChatKind)> {
    query
        .message
        .as_ref()
        .map(|message| (message.chat().id, chat_kind(message.chat())))
}

/// Maps a `from` user: service accounts never act as users.
fn actor_from_user(user: &User) -> Actor {
    if user.id.is_channel() {
        // Inconsistent update, but Channel_Bot must never act as a person.
        Actor::ForeignChannel
    } else if user.is_bot || user.id.is_anonymous() || user.id.is_telegram() {
        // Bots and service accounts without `sender_chat` carry no identity.
        Actor::Unknown
    } else {
        Actor::User(user.id)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    const GROUP_ID: i64 = -100_200_300;
    const OTHER_CHANNEL_ID: i64 = -100_999_888;
    const USER_ID: u64 = 5_550_001;
    const OTHER_USER_ID: u64 = 5_550_002;

    fn fixture(json: &str) -> Value {
        serde_json::from_str(json).unwrap()
    }

    fn user(id: u64) -> Value {
        let mut value = fixture(testdata!("auth_actor/user.json"));
        value["id"] = id.into();
        value
    }

    fn group_chat() -> Value {
        let mut value = fixture(testdata!("auth_actor/supergroup_chat.json"));
        value["id"] = GROUP_ID.into();
        value
    }

    fn channel_chat(id: i64) -> Value {
        let mut value = fixture(testdata!("auth_actor/channel_chat.json"));
        value["id"] = id.into();
        value
    }

    fn private_chat(id: u64) -> Value {
        let mut value = fixture(testdata!("auth_actor/private_chat.json"));
        value["id"] = id.into();
        value
    }

    fn channel_bot() -> Value {
        fixture(testdata!("auth_actor/channel_bot.json"))
    }

    fn other_bot() -> Value {
        fixture(testdata!("auth_actor/other_bot.json"))
    }

    fn text_message(chat: Value) -> Value {
        let mut value = fixture(testdata!("auth_actor/text_message.json"));
        value["chat"] = chat;
        value
    }

    fn message(chat: Value, from: Option<Value>, sender_chat: Option<Value>) -> Message {
        let mut value = text_message(chat);
        if let Some(from) = from {
            value["from"] = from;
        }
        if let Some(sender_chat) = sender_chat {
            value["sender_chat"] = sender_chat;
        }
        serde_json::from_value(value).unwrap()
    }

    fn callback(from: Value, message: Option<Value>) -> CallbackQuery {
        let mut value = fixture(testdata!("auth_actor/callback_query.json"));
        value["from"] = from;
        if let Some(message) = message {
            value["message"] = message;
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn sender_chat_equal_to_chat_is_anonymous_admin() {
        let msg = message(
            group_chat(),
            Some(fixture(testdata!("auth_actor/group_anonymous_bot.json"))),
            Some(group_chat()),
        );
        assert_eq!(actor_from_message(&msg), Actor::AnonymousAdmin);
    }

    #[test]
    fn anonymous_admin_without_from_is_still_recognised() {
        let msg = message(group_chat(), None, Some(group_chat()));
        assert_eq!(actor_from_message(&msg), Actor::AnonymousAdmin);
    }

    #[test]
    fn foreign_channel_sender_chat_is_foreign() {
        let msg = message(
            group_chat(),
            Some(channel_bot()),
            Some(channel_chat(OTHER_CHANNEL_ID)),
        );
        assert_eq!(actor_from_message(&msg), Actor::ForeignChannel);
    }

    #[test]
    fn foreign_sender_chat_wins_over_real_from() {
        // A real-looking `from` must not turn a channel post into a user.
        let msg = message(
            group_chat(),
            Some(user(USER_ID)),
            Some(channel_chat(OTHER_CHANNEL_ID)),
        );
        assert_eq!(actor_from_message(&msg), Actor::ForeignChannel);
    }

    #[test]
    fn message_without_from_is_unknown_without_panic() {
        let msg = message(group_chat(), None, None);
        assert_eq!(actor_from_message(&msg), Actor::Unknown);
    }

    #[test]
    fn plain_user_message_gives_user() {
        let msg = message(group_chat(), Some(user(USER_ID)), None);
        assert_eq!(actor_from_message(&msg), Actor::User(UserId(USER_ID)));
    }

    #[test]
    fn service_accounts_are_never_users() {
        let telegram = fixture(testdata!("auth_actor/telegram_service_account.json"));
        let msg = message(group_chat(), Some(telegram), None);
        assert_eq!(actor_from_message(&msg), Actor::Unknown);

        let anon_without_sender_chat = fixture(testdata!(
            "auth_actor/group_anonymous_bot_without_username.json"
        ));
        let msg = message(group_chat(), Some(anon_without_sender_chat), None);
        assert_eq!(actor_from_message(&msg), Actor::Unknown);

        let msg = message(group_chat(), Some(channel_bot()), None);
        assert_eq!(actor_from_message(&msg), Actor::ForeignChannel);

        let msg = message(group_chat(), Some(other_bot()), None);
        assert_eq!(actor_from_message(&msg), Actor::Unknown);
    }

    #[test]
    fn callback_actor_is_query_from_not_message_author() {
        // The message with buttons was sent by an admin; a member presses.
        let mut admins_message = text_message(group_chat());
        admins_message["message_id"] = 10.into();
        admins_message["from"] = user(OTHER_USER_ID);
        admins_message["text"] = "menu".into();
        let query = callback(user(USER_ID), Some(admins_message));
        assert_eq!(actor_from_callback(&query), Actor::User(UserId(USER_ID)));
        assert_eq!(
            callback_chat(&query),
            Some((ChatId(GROUP_ID), ChatKind::Supergroup))
        );
    }

    #[test]
    fn callback_from_bot_account_is_unknown() {
        let query = callback(other_bot(), None);
        assert_eq!(actor_from_callback(&query), Actor::Unknown);
        assert_eq!(callback_chat(&query), None);
    }

    #[test]
    fn callback_on_inaccessible_message_still_has_chat() {
        let mut inaccessible = fixture(testdata!("auth_actor/inaccessible_message.json"));
        inaccessible["chat"] = group_chat();
        let query = callback(user(USER_ID), Some(inaccessible));
        assert_eq!(
            callback_chat(&query),
            Some((ChatId(GROUP_ID), ChatKind::Supergroup))
        );
    }

    #[test]
    fn chat_kind_is_mapped_exhaustively() {
        let cases = [
            (private_chat(USER_ID), ChatKind::Private),
            (
                fixture(testdata!("auth_actor/group_chat.json")),
                ChatKind::Group,
            ),
            (group_chat(), ChatKind::Supergroup),
            (channel_chat(OTHER_CHANNEL_ID), ChatKind::Channel),
        ];
        for (chat, expected) in cases {
            let chat: Chat = serde_json::from_value(chat).unwrap();
            assert_eq!(chat_kind(&chat), expected);
        }
    }

    #[test]
    fn chat_kind_round_trips_with_storage() {
        for kind in [
            ChatKind::Private,
            ChatKind::Group,
            ChatKind::Supergroup,
            ChatKind::Channel,
        ] {
            let stored = StoredChatKind::from(kind);
            assert_eq!(ChatKind::from(stored), kind);
        }
    }

    #[test]
    fn group_anonymous_bot_constant_matches_teloxide() {
        assert!(GROUP_ANONYMOUS_BOT.is_anonymous());
    }

    #[test]
    fn private_message_actor_is_chat_owner() {
        let msg = message(private_chat(USER_ID), Some(user(USER_ID)), None);
        assert_eq!(actor_from_message(&msg), Actor::User(UserId(USER_ID)));
        assert_eq!(chat_kind(&msg.chat), ChatKind::Private);
    }
}
