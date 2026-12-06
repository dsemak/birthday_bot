//! Classification of Bot API errors into an [`ErrorKind`] and a stable code.
//!
//! [`ApiError`] keeps only static strings: a Telegram description or raw response body may
//! contain message text.

use std::fmt;
use std::time::Duration;

use teloxide::types::ChatId;
use teloxide::{ApiError as TgApiError, DownloadError, RequestError};
use thiserror::Error;

/// Why the bot can no longer write to a chat; stored in `chats.status_reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatGoneReason {
    /// 403 "bot was blocked by the user" (private chat).
    Blocked,
    /// 403 "bot was kicked from the group/supergroup chat".
    Kicked,
    /// 403 "bot is not a member of the … chat".
    Left,
    /// 403 "user is deactivated" (deleted account).
    UserDeactivated,
    /// 400 "chat not found".
    ChatNotFound,
    /// 400/403 "group chat was deactivated" / "group is deactivated".
    GroupDeactivated,
    /// 403 "bot can't initiate conversation with a user".
    CantInitiate,
}

impl ChatGoneReason {
    /// Value stored in `chats.status_reason`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Kicked => "kicked",
            Self::Left => "left",
            Self::UserDeactivated => "user_deactivated",
            Self::ChatNotFound => "chat_not_found",
            Self::GroupDeactivated => "group_deactivated",
            Self::CantInitiate => "cant_initiate",
        }
    }
}

impl fmt::Display for ChatGoneReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the caller should do about a failed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// 429: wait at least this long before the next request to the chat.
    RetryAfter(Duration),
    /// The bot cannot write to the chat any more.
    ChatGone(ChatGoneReason),
    /// The group became a supergroup with this id (`migrate_to_chat_id`).
    Migrated(ChatId),
    /// Network failure, timeout or server error: retry with backoff.
    Transient,
    /// The request itself is wrong; a retry gives the same result.
    Permanent,
}

/// Classified Bot API error without any text from the response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error("telegram api error: {code}")]
pub struct ApiError {
    kind: ErrorKind,
    code: &'static str,
}

impl ApiError {
    /// Error with an explicit kind and code, for local checks.
    pub const fn new(kind: ErrorKind, code: &'static str) -> Self {
        Self { kind, code }
    }

    /// 429 with the given delay.
    pub const fn retry_after(delay: Duration) -> Self {
        Self::new(ErrorKind::RetryAfter(delay), "retry_after")
    }

    /// The chat is gone for `reason`; the code equals the reason.
    pub const fn chat_gone(reason: ChatGoneReason) -> Self {
        Self::new(ErrorKind::ChatGone(reason), reason.as_str())
    }

    /// The group migrated to `new_chat`.
    pub const fn migrated(new_chat: ChatId) -> Self {
        Self::new(ErrorKind::Migrated(new_chat), "migrated")
    }

    /// A transient failure with `code`.
    pub const fn transient(code: &'static str) -> Self {
        Self::new(ErrorKind::Transient, code)
    }

    /// A permanent failure with `code`.
    pub const fn permanent(code: &'static str) -> Self {
        Self::new(ErrorKind::Permanent, code)
    }

    /// The classified kind.
    pub const fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Stable code for logs and the journal, e.g. `"bot_blocked"`.
    pub const fn code(&self) -> &'static str {
        self.code
    }

    /// 409 from `getUpdates`: another instance polls with the same token, so this one must exit.
    pub fn is_conflict(&self) -> bool {
        self.code == codes::CONFLICT
    }

    /// 401: the token is invalid, retrying is pointless.
    pub fn is_invalid_token(&self) -> bool {
        self.code == codes::INVALID_TOKEN
    }
}

/// Stable codes produced by the classification.
pub mod codes {
    /// 409 Conflict on `getUpdates`.
    pub const CONFLICT: &str = "conflict";
    /// 401 invalid token.
    pub const INVALID_TOKEN: &str = "invalid_token";
    /// Text longer than 4096 UTF-16 code units.
    pub const MESSAGE_TOO_LONG: &str = "message_too_long";
    /// Empty or whitespace-only text.
    pub const MESSAGE_TEXT_EMPTY: &str = "message_text_empty";
    /// `editMessageText` with unchanged content.
    pub const MESSAGE_NOT_MODIFIED: &str = "message_not_modified";
    /// The message to edit does not exist or cannot be edited.
    pub const MESSAGE_CANT_BE_EDITED: &str = "message_cant_be_edited";
    /// The callback query is too old or already answered.
    pub const INVALID_QUERY_ID: &str = "invalid_query_id";
    /// Request timed out.
    pub const TIMEOUT: &str = "timeout";
    /// Other network failure.
    pub const NETWORK: &str = "network";
    /// Local I/O failure.
    pub const IO: &str = "io";
    /// The response was not valid JSON (often an HTML error page of a proxy).
    pub const INVALID_JSON: &str = "invalid_json";
    /// 5xx or an unrecognised server-side description.
    pub const SERVER_ERROR: &str = "server_error";
    /// 429 without `retry_after`.
    pub const TOO_MANY_REQUESTS: &str = "too_many_requests";
    /// Any other 400.
    pub const BAD_REQUEST: &str = "bad_request";
    /// Any other 401/403.
    pub const FORBIDDEN: &str = "forbidden";
    /// The bot lacks rights in the chat.
    pub const NOT_ENOUGH_RIGHTS: &str = "not_enough_rights";
    /// Invalid inline keyboard (button data or URL).
    pub const BAD_KEYBOARD: &str = "bad_keyboard";
    /// Telegram failed to parse our HTML.
    pub const CANT_PARSE_ENTITIES: &str = "cant_parse_entities";
    /// The file id is invalid or the file is too big for the Bot API.
    pub const BAD_FILE: &str = "bad_file";
    /// The user to look up does not exist.
    pub const USER_NOT_FOUND: &str = "user_not_found";
}

/// Classifies a teloxide request error.
pub fn classify(error: &RequestError) -> ApiError {
    match error {
        RequestError::RetryAfter(seconds) => ApiError::retry_after(seconds.duration()),
        RequestError::MigrateToChatId(chat) => ApiError::migrated(*chat),
        RequestError::Api(api) => classify_api(api),
        RequestError::Network(source) if source.is_timeout() => ApiError::transient(codes::TIMEOUT),
        RequestError::Network(_) => ApiError::transient(codes::NETWORK),
        RequestError::InvalidJson { .. } => ApiError::transient(codes::INVALID_JSON),
        RequestError::Io(_) => ApiError::transient(codes::IO),
    }
}

/// Classifies a download stream failure as transient. Only a static code is kept: the source
/// may carry the file URL with the token.
pub fn classify_download(error: &DownloadError) -> ApiError {
    match error {
        DownloadError::Network(source) if source.is_timeout() => {
            ApiError::transient(codes::TIMEOUT)
        }
        DownloadError::Network(_) => ApiError::transient(codes::NETWORK),
        DownloadError::Io(_) => ApiError::transient(codes::IO),
    }
}

fn classify_api(error: &TgApiError) -> ApiError {
    use ChatGoneReason as R;
    match error {
        TgApiError::BotBlocked => ApiError::chat_gone(R::Blocked),
        TgApiError::BotKicked
        | TgApiError::BotKickedFromSupergroup
        | TgApiError::BotKickedFromChannel => ApiError::chat_gone(R::Kicked),
        TgApiError::UserDeactivated => ApiError::chat_gone(R::UserDeactivated),
        TgApiError::ChatNotFound => ApiError::chat_gone(R::ChatNotFound),
        TgApiError::GroupDeactivated => ApiError::chat_gone(R::GroupDeactivated),
        TgApiError::CantInitiateConversation => ApiError::chat_gone(R::CantInitiate),
        TgApiError::TerminatedByOtherGetUpdates => ApiError::permanent(codes::CONFLICT),
        TgApiError::InvalidToken => ApiError::permanent(codes::INVALID_TOKEN),
        TgApiError::MessageIsTooLong | TgApiError::EditedMessageIsTooLong => {
            ApiError::permanent(codes::MESSAGE_TOO_LONG)
        }
        TgApiError::MessageTextIsEmpty => ApiError::permanent(codes::MESSAGE_TEXT_EMPTY),
        TgApiError::MessageNotModified => ApiError::permanent(codes::MESSAGE_NOT_MODIFIED),
        TgApiError::MessageCantBeEdited
        | TgApiError::MessageToEditNotFound
        | TgApiError::MessageIdInvalid => ApiError::permanent(codes::MESSAGE_CANT_BE_EDITED),
        TgApiError::InvalidQueryId => ApiError::permanent(codes::INVALID_QUERY_ID),
        TgApiError::NotEnoughRightsToPostMessages
        | TgApiError::NotEnoughRightsToPinMessage
        | TgApiError::NotEnoughRightsToManagePins
        | TgApiError::NotEnoughRightsToChangeChatPermissions
        | TgApiError::NotEnoughRightsToRestrict => ApiError::permanent(codes::NOT_ENOUGH_RIGHTS),
        TgApiError::ButtonDataInvalid
        | TgApiError::ButtonUrlInvalid
        | TgApiError::TextButtonsAreUnallowed => ApiError::permanent(codes::BAD_KEYBOARD),
        TgApiError::CantParseEntities(_) => ApiError::permanent(codes::CANT_PARSE_ENTITIES),
        TgApiError::WrongFileId
        | TgApiError::WrongFileIdOrUrl
        | TgApiError::FileIdInvalid
        | TgApiError::RequestEntityTooLarge => ApiError::permanent(codes::BAD_FILE),
        TgApiError::UserNotFound => ApiError::permanent(codes::USER_NOT_FOUND),
        TgApiError::Unknown(description) => classify_description(description),
        _ => ApiError::permanent(codes::BAD_REQUEST),
    }
}

/// Classifies a description teloxide did not recognise; chat-gone cases are matched by
/// substring because Telegram keeps adding wordings.
fn classify_description(description: &str) -> ApiError {
    use ChatGoneReason as R;
    let text = description.to_ascii_lowercase();
    let gone = [
        ("bot was blocked by the user", R::Blocked),
        ("bot was kicked", R::Kicked),
        ("bot is not a member", R::Left),
        ("user is deactivated", R::UserDeactivated),
        ("chat not found", R::ChatNotFound),
        ("group chat was deactivated", R::GroupDeactivated),
        ("group is deactivated", R::GroupDeactivated),
        ("bot can't initiate conversation", R::CantInitiate),
    ];
    if let Some((_, reason)) = gone.iter().find(|(needle, _)| text.contains(needle)) {
        return ApiError::chat_gone(*reason);
    }
    if text.contains("message is too long") {
        return ApiError::permanent(codes::MESSAGE_TOO_LONG);
    }
    if text.starts_with("too many requests") {
        return ApiError::transient(codes::TOO_MANY_REQUESTS);
    }
    if text.starts_with("conflict") {
        return ApiError::permanent(codes::CONFLICT);
    }
    if text.starts_with("bad request") {
        return ApiError::permanent(codes::BAD_REQUEST);
    }
    if text.starts_with("forbidden") || text.starts_with("unauthorized") {
        return ApiError::permanent(codes::FORBIDDEN);
    }
    // teloxide drops the numeric error_code, so anything not recognised as a client error is
    // treated as a server failure and retried.
    ApiError::transient(codes::SERVER_ERROR)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;

    use teloxide::types::Seconds;

    use super::*;

    fn api(error: TgApiError) -> ApiError {
        classify(&RequestError::Api(error))
    }

    fn unknown(text: &str) -> ApiError {
        api(TgApiError::Unknown(text.to_owned()))
    }

    #[test]
    fn retry_after_keeps_delay() {
        let error = classify(&RequestError::RetryAfter(Seconds::from_seconds(5)));
        assert_eq!(error.kind(), ErrorKind::RetryAfter(Duration::from_secs(5)));
        assert_eq!(error.code(), "retry_after");
    }

    #[test]
    fn migrate_to_chat_id_carries_new_id() {
        let error = classify(&RequestError::MigrateToChatId(ChatId(-100_123)));
        assert_eq!(error.kind(), ErrorKind::Migrated(ChatId(-100_123)));
        assert_eq!(error.code(), "migrated");
    }

    #[test]
    fn known_chat_gone_errors() {
        use ChatGoneReason as R;
        let cases = [
            (TgApiError::BotBlocked, R::Blocked),
            (TgApiError::BotKicked, R::Kicked),
            (TgApiError::BotKickedFromSupergroup, R::Kicked),
            (TgApiError::BotKickedFromChannel, R::Kicked),
            (TgApiError::UserDeactivated, R::UserDeactivated),
            (TgApiError::ChatNotFound, R::ChatNotFound),
            (TgApiError::GroupDeactivated, R::GroupDeactivated),
            (TgApiError::CantInitiateConversation, R::CantInitiate),
        ];
        for (error, reason) in cases {
            let classified = api(error);
            assert_eq!(classified.kind(), ErrorKind::ChatGone(reason));
            assert_eq!(classified.code(), reason.as_str());
        }
    }

    #[test]
    fn unrecognised_chat_gone_wordings() {
        use ChatGoneReason as R;
        let cases = [
            ("Forbidden: bot was kicked from the group chat", R::Kicked),
            (
                "Forbidden: the group chat was deactivated",
                R::GroupDeactivated,
            ),
            (
                "Forbidden: bot is not a member of the supergroup chat",
                R::Left,
            ),
            (
                "Forbidden: bot is not a member of the channel chat",
                R::Left,
            ),
            ("Forbidden: bot was blocked by the user", R::Blocked),
            ("Bad Request: chat not found", R::ChatNotFound),
            ("Forbidden: user is deactivated", R::UserDeactivated),
        ];
        for (text, reason) in cases {
            assert_eq!(unknown(text).kind(), ErrorKind::ChatGone(reason), "{text}");
        }
    }

    #[test]
    fn server_and_network_errors_are_transient() {
        for text in [
            "Internal Server Error",
            "Bad Gateway",
            "Gateway Timeout",
            "Service Unavailable",
            "",
        ] {
            let error = unknown(text);
            assert_eq!(error.kind(), ErrorKind::Transient, "{text}");
            assert_eq!(error.code(), codes::SERVER_ERROR);
        }
        let too_many = unknown("Too Many Requests: retry later");
        assert_eq!(too_many.kind(), ErrorKind::Transient);
        let io = classify(&RequestError::Io(Arc::new(io::Error::other("x"))));
        assert_eq!(io.kind(), ErrorKind::Transient);
        assert_eq!(io.code(), codes::IO);
        let json_error = serde_json::from_str::<u8>("<html>").unwrap_err();
        let json = classify(&RequestError::InvalidJson {
            source: Arc::new(json_error),
            raw: "<html>502 Bad Gateway</html>".into(),
        });
        assert_eq!(json.kind(), ErrorKind::Transient);
        assert_eq!(json.code(), codes::INVALID_JSON);
        let download = classify_download(&DownloadError::Io(Arc::new(io::Error::other("x"))));
        assert_eq!(download.kind(), ErrorKind::Transient);
    }

    #[test]
    fn client_errors_are_permanent() {
        let cases = [
            (TgApiError::MessageIsTooLong, codes::MESSAGE_TOO_LONG),
            (TgApiError::EditedMessageIsTooLong, codes::MESSAGE_TOO_LONG),
            (TgApiError::MessageTextIsEmpty, codes::MESSAGE_TEXT_EMPTY),
            (TgApiError::MessageNotModified, codes::MESSAGE_NOT_MODIFIED),
            (
                TgApiError::MessageToEditNotFound,
                codes::MESSAGE_CANT_BE_EDITED,
            ),
            (TgApiError::InvalidQueryId, codes::INVALID_QUERY_ID),
            (
                TgApiError::NotEnoughRightsToPostMessages,
                codes::NOT_ENOUGH_RIGHTS,
            ),
            (TgApiError::ButtonDataInvalid, codes::BAD_KEYBOARD),
            (TgApiError::WrongFileId, codes::BAD_FILE),
            (TgApiError::UserNotFound, codes::USER_NOT_FOUND),
            (TgApiError::CantParseUrl, codes::BAD_REQUEST),
            (
                TgApiError::CantParseEntities("Bad Request: can't parse entities".to_owned()),
                codes::CANT_PARSE_ENTITIES,
            ),
        ];
        for (error, code) in cases {
            let classified = api(error);
            assert_eq!(classified.kind(), ErrorKind::Permanent);
            assert_eq!(classified.code(), code);
        }
        for (text, code) in [
            ("Bad Request: PEER_ID_INVALID", codes::BAD_REQUEST),
            ("Bad Request: message is too long", codes::MESSAGE_TOO_LONG),
            (
                "Forbidden: not enough rights to send text messages",
                codes::FORBIDDEN,
            ),
            ("Unauthorized", codes::FORBIDDEN),
        ] {
            let classified = unknown(text);
            assert_eq!(classified.kind(), ErrorKind::Permanent, "{text}");
            assert_eq!(classified.code(), code, "{text}");
        }
    }

    #[test]
    fn conflict_and_invalid_token_are_detectable() {
        let conflict = api(TgApiError::TerminatedByOtherGetUpdates);
        assert!(conflict.is_conflict());
        assert_eq!(conflict.kind(), ErrorKind::Permanent);
        assert!(
            unknown("Conflict: can't use getUpdates method while webhook is active").is_conflict()
        );
        let token = api(TgApiError::InvalidToken);
        assert!(token.is_invalid_token());
        assert!(!token.is_conflict());
    }

    #[test]
    fn error_text_is_not_kept() {
        let error = unknown("Bad Request: Zyxwvut Qponml");
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(!text.contains("Zyxwvut"), "{text}");
        }
        assert_eq!(error.to_string(), "telegram api error: bad_request");
    }

    #[test]
    fn chat_gone_reasons_are_distinct_status_values() {
        use ChatGoneReason as R;
        let all = [
            R::Blocked,
            R::Kicked,
            R::Left,
            R::UserDeactivated,
            R::ChatNotFound,
            R::GroupDeactivated,
            R::CantInitiate,
        ];
        let mut values: Vec<&str> = all.iter().map(|r| r.as_str()).collect();
        values.sort_unstable();
        values.dedup();
        assert_eq!(values.len(), all.len());
        assert_eq!(R::Kicked.to_string(), "kicked");
    }
}
