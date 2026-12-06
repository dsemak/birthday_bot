//! The [`TelegramApi`] trait and its production implementation [`TeloxideApi`].
//!
//! Texts are checked locally before a request ([`check_text`]), so callers must split long
//! texts with [`split_message`](super::format::split_message). Downloads are in-memory and
//! capped by a limit; the caller checks the declared size before `getFile`.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::StreamExt;
use teloxide::adaptors::Throttle;
use teloxide::net::Download;
use teloxide::payloads::setters::*;
use teloxide::requests::Requester;
use teloxide::types::{
    BotCommand, BotCommandScope, CallbackQueryId, ChatId, ChatMemberKind, FileId, ForceReply,
    InputFile, LinkPreviewOptions, MessageId, ParseMode, ReplyParameters, UserId,
};
use teloxide::{Bot, DownloadError};

use super::errors::{self, codes, ApiError};
use super::format::{Html, MAX_MESSAGE_UTF16};
use super::keyboards::InlineKeyboard;
use super::LimitedBuffer;
use crate::i18n::Lang;

/// Result of a Bot API call.
pub type ApiResult<T> = Result<T, ApiError>;

/// Boxed future returned by [`TelegramApi`] methods.
pub type ApiFuture<'a, T> = BoxFuture<'a, ApiResult<T>>;

/// Shared handle to the Telegram API.
pub type SharedTelegram = Arc<dyn TelegramApi>;

/// Maximum callback answer length in characters.
const MAX_CALLBACK_ANSWER_CHARS: usize = 200;

/// Reply markup of an outgoing message; Telegram allows one kind per message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Markup {
    /// No markup.
    #[default]
    None,
    /// Inline keyboard under the message.
    Inline(InlineKeyboard),
    /// Selective `ForceReply`: in groups the bot sees only replies to its own messages.
    ForceReply,
}

/// Options of [`TelegramApi::send_text`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SendOptions {
    /// Reply markup.
    pub markup: Markup,
    /// Message to reply to; sent even if the original was deleted.
    pub reply_to: Option<MessageId>,
}

impl SendOptions {
    /// No markup, not a reply.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches an inline keyboard (an empty keyboard means no markup).
    #[must_use]
    pub fn keyboard(mut self, keyboard: InlineKeyboard) -> Self {
        self.markup = if keyboard.is_empty() {
            Markup::None
        } else {
            Markup::Inline(keyboard)
        };
        self
    }

    /// Requests a selective `ForceReply`.
    #[must_use]
    pub fn force_reply(mut self) -> Self {
        self.markup = Markup::ForceReply;
        self
    }

    /// Sends the message as a reply to `message`.
    #[must_use]
    pub fn reply_to(mut self, message: MessageId) -> Self {
        self.reply_to = Some(message);
        self
    }
}

/// Status of a chat member as reported by `getChatMember`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemberStatus {
    /// Creator of the chat.
    Owner,
    /// Administrator.
    Administrator,
    /// Ordinary member.
    Member,
    /// Restricted, but still a member.
    Restricted,
    /// Not a member (left, or restricted and not a member).
    Left,
    /// Banned.
    Banned,
}

impl From<&ChatMemberKind> for MemberStatus {
    fn from(kind: &ChatMemberKind) -> Self {
        match kind {
            ChatMemberKind::Owner(_) => Self::Owner,
            ChatMemberKind::Administrator(_) => Self::Administrator,
            ChatMemberKind::Member(_) => Self::Member,
            ChatMemberKind::Restricted(restricted) if restricted.is_member => Self::Restricted,
            ChatMemberKind::Restricted(_) | ChatMemberKind::Left => Self::Left,
            ChatMemberKind::Banned(_) => Self::Banned,
        }
    }
}

/// Error code of [`TelegramApi::download`] when the content exceeds the limit.
pub const DOWNLOAD_LIMIT_EXCEEDED: &str = "download_limit_exceeded";

/// Metadata of a file returned by `getFile`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    /// Size in bytes; `u32::MAX` when unknown, so it never passes a size check.
    pub size: u64,
    /// Server path for [`TelegramApi::download`]; not logged.
    pub path: String,
}

/// Minimal Bot API surface used by the bot.
///
/// Implementations must not log texts, names or raw responses: they carry personal data.
pub trait TelegramApi: Send + Sync + fmt::Debug {
    /// Sends an HTML text and returns the new message id.
    fn send_text<'a>(
        &'a self,
        chat: ChatId,
        text: &'a Html,
        options: SendOptions,
    ) -> ApiFuture<'a, MessageId>;

    /// Replaces the text and keyboard of a bot message; `None` removes the keyboard.
    fn edit_text<'a>(
        &'a self,
        chat: ChatId,
        message: MessageId,
        text: &'a Html,
        keyboard: Option<InlineKeyboard>,
    ) -> ApiFuture<'a, ()>;

    /// Answers a callback query with an optional plain-text notice or alert, cut to 200 chars.
    fn answer_callback<'a>(
        &'a self,
        query: &'a CallbackQueryId,
        text: Option<&'a str>,
        alert: bool,
    ) -> ApiFuture<'a, ()>;

    /// Status of `user` in `chat`.
    fn get_chat_member(&self, chat: ChatId, user: UserId) -> ApiFuture<'_, MemberStatus>;

    /// Sends a file from memory and returns the new message id.
    fn send_document<'a>(
        &'a self,
        chat: ChatId,
        file_name: &'a str,
        bytes: Vec<u8>,
    ) -> ApiFuture<'a, MessageId>;

    /// Sets the command list for `scope`, optionally for one language.
    fn set_my_commands<'a>(
        &'a self,
        scope: BotCommandScope,
        lang: Option<Lang>,
        commands: &'a [BotCommand],
    ) -> ApiFuture<'a, ()>;

    /// Calls `getFile`. The caller checks the size declared in the update first.
    fn get_file_meta<'a>(&'a self, file_id: &'a FileId) -> ApiFuture<'a, FileInfo>;

    /// Downloads into memory; fails with [`DOWNLOAD_LIMIT_EXCEEDED`] as soon as more than
    /// `limit` bytes arrive, whatever size Telegram reported.
    fn download<'a>(&'a self, path: &'a str, limit: u64) -> ApiFuture<'a, Vec<u8>>;
}

/// Rejects blank texts and texts over [`MAX_MESSAGE_UTF16`] locally, without a request.
pub fn check_text(text: &Html) -> ApiResult<()> {
    if text.is_blank() {
        return Err(ApiError::permanent(codes::MESSAGE_TEXT_EMPTY));
    }
    if text.utf16_len() > MAX_MESSAGE_UTF16 {
        return Err(ApiError::permanent(codes::MESSAGE_TOO_LONG));
    }
    Ok(())
}

/// Cuts a callback answer to [`MAX_CALLBACK_ANSWER_CHARS`] characters.
pub fn truncate_callback_text(text: &str) -> Cow<'_, str> {
    match text.char_indices().nth(MAX_CALLBACK_ANSWER_CHARS) {
        Some((end, _)) => Cow::Owned(text.get(..end).unwrap_or(text).to_owned()),
        None => Cow::Borrowed(text),
    }
}

fn disabled_link_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

/// Production implementation over `Throttle<Bot>`; sends HTML with link previews disabled.
///
/// Share one throttled bot with the dispatcher so both use one set of rate limits.
#[derive(Clone)]
pub struct TeloxideApi {
    bot: Throttle<Bot>,
}

impl TeloxideApi {
    /// Wraps a throttled bot.
    pub fn new(bot: Throttle<Bot>) -> Self {
        Self { bot }
    }
}

impl fmt::Debug for TeloxideApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the bot: it holds the token.
        f.write_str("TeloxideApi")
    }
}

impl TelegramApi for TeloxideApi {
    fn send_text<'a>(
        &'a self,
        chat: ChatId,
        text: &'a Html,
        options: SendOptions,
    ) -> ApiFuture<'a, MessageId> {
        Box::pin(async move {
            check_text(text)?;
            let mut request = self
                .bot
                .send_message(chat, text.render())
                .parse_mode(ParseMode::Html)
                .link_preview_options(disabled_link_preview());
            if let Some(message) = options.reply_to {
                request = request
                    .reply_parameters(ReplyParameters::new(message).allow_sending_without_reply());
            }
            request = match options.markup {
                Markup::None => request,
                Markup::Inline(keyboard) => request.reply_markup(keyboard.to_markup()),
                Markup::ForceReply => request.reply_markup(ForceReply::new().selective()),
            };
            let message = request.await.map_err(|error| errors::classify(&error))?;
            Ok(message.id)
        })
    }

    fn edit_text<'a>(
        &'a self,
        chat: ChatId,
        message: MessageId,
        text: &'a Html,
        keyboard: Option<InlineKeyboard>,
    ) -> ApiFuture<'a, ()> {
        Box::pin(async move {
            check_text(text)?;
            let mut request = self
                .bot
                .edit_message_text(chat, message, text.render())
                .parse_mode(ParseMode::Html)
                .link_preview_options(disabled_link_preview());
            if let Some(keyboard) = keyboard {
                request = request.reply_markup(keyboard.to_markup());
            }
            request.await.map_err(|error| errors::classify(&error))?;
            Ok(())
        })
    }

    fn answer_callback<'a>(
        &'a self,
        query: &'a CallbackQueryId,
        text: Option<&'a str>,
        alert: bool,
    ) -> ApiFuture<'a, ()> {
        Box::pin(async move {
            let mut request = self.bot.answer_callback_query(query.clone());
            if let Some(text) = text {
                request = request.text(truncate_callback_text(text).into_owned());
            }
            if alert {
                request = request.show_alert(true);
            }
            request.await.map_err(|error| errors::classify(&error))?;
            Ok(())
        })
    }

    fn get_chat_member(&self, chat: ChatId, user: UserId) -> ApiFuture<'_, MemberStatus> {
        Box::pin(async move {
            let member = self
                .bot
                .get_chat_member(chat, user)
                .await
                .map_err(|error| errors::classify(&error))?;
            Ok(MemberStatus::from(&member.kind))
        })
    }

    fn send_document<'a>(
        &'a self,
        chat: ChatId,
        file_name: &'a str,
        bytes: Vec<u8>,
    ) -> ApiFuture<'a, MessageId> {
        Box::pin(async move {
            let file = InputFile::memory(bytes).file_name(file_name.to_owned());
            let message = self
                .bot
                .send_document(chat, file)
                .await
                .map_err(|error| errors::classify(&error))?;
            Ok(message.id)
        })
    }

    fn set_my_commands<'a>(
        &'a self,
        scope: BotCommandScope,
        lang: Option<Lang>,
        commands: &'a [BotCommand],
    ) -> ApiFuture<'a, ()> {
        Box::pin(async move {
            let mut request = self.bot.set_my_commands(commands.to_vec()).scope(scope);
            if let Some(lang) = lang {
                request = request.language_code(lang.code());
            }
            request.await.map_err(|error| errors::classify(&error))?;
            Ok(())
        })
    }

    fn get_file_meta<'a>(&'a self, file_id: &'a FileId) -> ApiFuture<'a, FileInfo> {
        Box::pin(async move {
            let file = self
                .bot
                .get_file(file_id.clone())
                .await
                .map_err(|error| errors::classify(&error))?;
            Ok(FileInfo {
                size: u64::from(file.meta.size),
                path: file.path,
            })
        })
    }

    fn download<'a>(&'a self, path: &'a str, limit: u64) -> ApiFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let mut buffer = LimitedBuffer::new(limit);
            let mut stream = Box::pin(self.bot.download_file_stream(path));
            while let Some(chunk) = stream.next().await {
                // The reqwest error may carry the URL with the token: keep only its class.
                let chunk = chunk
                    .map_err(|error| errors::classify_download(&DownloadError::from(error)))?;
                buffer.push(&chunk)?;
            }
            Ok(buffer.into_bytes())
        })
    }
}

#[cfg(test)]
mod tests {
    use teloxide::types::{ChatMember, ChatMemberKind};

    use super::*;
    use crate::telegram::callback::CallbackData;
    use crate::telegram::errors::ErrorKind;

    #[test]
    fn check_text_rejects_blank_and_too_long() {
        assert_eq!(
            check_text(&Html::text("  \n ")).unwrap_err().code(),
            codes::MESSAGE_TEXT_EMPTY
        );
        let long = Html::text(&"x".repeat(MAX_MESSAGE_UTF16 + 1));
        let error = check_text(&long).unwrap_err();
        assert_eq!(error.code(), codes::MESSAGE_TOO_LONG);
        assert_eq!(error.kind(), ErrorKind::Permanent);
        assert!(check_text(&Html::text(&"x".repeat(MAX_MESSAGE_UTF16))).is_ok());
        // The limit is in UTF-16 after entity parsing: 4096 `&` fit.
        assert!(check_text(&Html::text(&"&".repeat(MAX_MESSAGE_UTF16))).is_ok());
    }

    #[test]
    fn callback_answer_is_cut_to_200_chars() {
        let short = "Кнопка устарела";
        assert!(matches!(truncate_callback_text(short), Cow::Borrowed(_)));
        let long = "ж".repeat(250);
        let cut = truncate_callback_text(&long);
        assert_eq!(cut.chars().count(), MAX_CALLBACK_ANSWER_CHARS);
    }

    #[test]
    fn send_options_builder_sets_markup_and_reply() {
        let keyboard = InlineKeyboard::new().button("x", CallbackData::Menu);
        let options = SendOptions::new()
            .keyboard(keyboard.clone())
            .reply_to(MessageId(5));
        assert_eq!(options.markup, Markup::Inline(keyboard));
        assert_eq!(options.reply_to, Some(MessageId(5)));
        assert_eq!(
            SendOptions::new().keyboard(InlineKeyboard::new()).markup,
            Markup::None
        );
        assert_eq!(SendOptions::new().force_reply().markup, Markup::ForceReply);
    }

    fn member(json: &str) -> ChatMemberKind {
        serde_json::from_str::<ChatMember>(json).unwrap().kind
    }

    #[test]
    fn member_status_maps_every_chat_member_kind() {
        assert_eq!(
            MemberStatus::from(&member(testdata!("telegram_api/chat_member_creator.json"))),
            MemberStatus::Owner
        );
        assert_eq!(
            MemberStatus::from(&member(testdata!("telegram_api/chat_member_member.json"))),
            MemberStatus::Member
        );
        assert_eq!(
            MemberStatus::from(&member(testdata!("telegram_api/chat_member_left.json"))),
            MemberStatus::Left
        );
        assert_eq!(
            MemberStatus::from(&member(testdata!("telegram_api/chat_member_kicked.json"))),
            MemberStatus::Banned
        );
        assert_eq!(
            MemberStatus::from(&member(testdata!(
                "telegram_api/chat_member_administrator.json"
            ))),
            MemberStatus::Administrator
        );
        let restricted = |is_member: bool| {
            let mut json: serde_json::Value =
                serde_json::from_str(testdata!("telegram_api/chat_member_restricted.json"))
                    .unwrap();
            json["is_member"] = is_member.into();
            json.to_string()
        };
        assert_eq!(
            MemberStatus::from(&member(&restricted(true))),
            MemberStatus::Restricted
        );
        assert_eq!(
            MemberStatus::from(&member(&restricted(false))),
            MemberStatus::Left
        );
    }

    // ---- getFile and download against a local HTTP mock ----

    mod http {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::{Arc, Mutex};
        use std::thread;

        use teloxide::adaptors::throttle::Limits;
        use teloxide::adaptors::Throttle;
        use teloxide::Bot;

        pub const TOKEN: &str = "123456:SYNTHETIC-TOKEN";
        pub const FILE_PATH: &str = "documents/file_7.json";

        /// Serves `getFile` (reporting `reported_size`) and the file body.
        pub struct Mock {
            pub url: String,
            pub requests: Arc<Mutex<Vec<String>>>,
        }

        impl Mock {
            pub fn start(reported_size: u64, body: Vec<u8>) -> Self {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let url = format!("http://{}/", listener.local_addr().unwrap());
                let requests = Arc::new(Mutex::new(Vec::new()));
                let log = requests.clone();
                thread::spawn(move || {
                    for stream in listener.incoming() {
                        let Ok(stream) = stream else { break };
                        let (log, body) = (log.clone(), body.clone());
                        thread::spawn(move || handle(stream, &log, reported_size, &body));
                    }
                });
                Self { url, requests }
            }

            pub fn bot(&self) -> Throttle<Bot> {
                let client = teloxide::net::default_reqwest_settings()
                    .no_proxy()
                    .build()
                    .unwrap();
                let bot = Bot::with_client(TOKEN, client).set_api_url(self.url.parse().unwrap());
                Throttle::new_spawn(bot, Limits::default())
            }

            pub fn requests(&self) -> Vec<String> {
                self.requests.lock().unwrap().clone()
            }
        }

        fn handle(mut stream: TcpStream, log: &Mutex<Vec<String>>, size: u64, body: &[u8]) {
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
            log.lock().unwrap().push(path.clone());
            let (content_type, payload) = if path.starts_with("/file/") {
                ("application/octet-stream", body.to_vec())
            } else if path.to_ascii_lowercase().ends_with("/getfile") {
                let mut json: serde_json::Value =
                    serde_json::from_str(testdata!("telegram_api/get_file.json")).unwrap();
                json["result"]["file_size"] = size.into();
                json["result"]["file_path"] = FILE_PATH.into();
                ("application/json", json.to_string().into_bytes())
            } else {
                (
                    "application/json",
                    testdata_bytes!("telegram_api/not_found.json").to_vec(),
                )
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // The client may hang up once it saw enough: ignore write errors.
            for part in payload.chunks(1024) {
                if stream.write_all(part).is_err() {
                    return;
                }
            }
        }
    }

    #[tokio::test]
    async fn teloxide_get_file_meta_and_download_in_memory() {
        let body = testdata_bytes!("telegram_api/import_v1.json").to_vec();
        let mock = http::Mock::start(body.len() as u64, body.clone());
        let api = TeloxideApi::new(mock.bot());
        let meta = api.get_file_meta(&FileId("F1".to_owned())).await.unwrap();
        assert_eq!(meta.size, body.len() as u64);
        assert_eq!(meta.path, http::FILE_PATH);
        let bytes = api.download(&meta.path, body.len() as u64).await.unwrap();
        assert_eq!(bytes, body);
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        // teloxide percent-encodes the `/` of the path.
        assert!(requests[1].starts_with("/file/bot"));
        assert!(requests[1].ends_with("file_7.json"));
    }

    #[tokio::test]
    async fn teloxide_download_stops_past_limit_even_if_size_lied() {
        let body = vec![b'x'; 200 * 1024];
        let mock = http::Mock::start(10, body);
        let api = TeloxideApi::new(mock.bot());
        let meta = api.get_file_meta(&FileId("F1".to_owned())).await.unwrap();
        assert_eq!(meta.size, 10);
        let error = api.download(&meta.path, 4096).await.unwrap_err();
        assert_eq!(error.code(), DOWNLOAD_LIMIT_EXCEEDED);
        assert_eq!(error.kind(), ErrorKind::Permanent);
    }

    #[tokio::test]
    async fn teloxide_download_error_hides_url_and_token() {
        // Nothing listens on this port, so reqwest fails with the token in its URL.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        drop(listener);
        let client = teloxide::net::default_reqwest_settings()
            .no_proxy()
            .build()
            .unwrap();
        let bot = Bot::with_client(http::TOKEN, client).set_api_url(url.parse().unwrap());
        let api = TeloxideApi::new(Throttle::new_spawn(
            bot,
            teloxide::adaptors::throttle::Limits::default(),
        ));
        let error = api.download(http::FILE_PATH, 1024).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Transient);
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains("SYNTHETIC"));
        assert!(!shown.contains("file_7"));
    }

    #[tokio::test]
    async fn teloxide_api_debug_hides_token() {
        use teloxide::adaptors::throttle::Limits;
        let bot = Throttle::new_spawn(Bot::new("123456:SYNTHETIC-TOKEN"), Limits::default());
        let api = TeloxideApi::new(bot);
        let debug = format!("{api:?}");
        assert_eq!(debug, "TeloxideApi");
        assert!(!format!("{:?}", api.clone()).contains("SYNTHETIC"));
    }
}
