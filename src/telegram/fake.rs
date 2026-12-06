//! In-memory [`TelegramApi`] for tests: records every request and lets a test script answers.
//!
//! Texts go through the production [`check_text`]; unknown `getChatMember` pairs default to
//! [`MemberStatus::Left`] (fail-safe).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use teloxide::types::{
    BotCommand, BotCommandScope, CallbackQueryId, ChatId, FileId, MessageId, UserId,
};

use super::api::{
    check_text, truncate_callback_text, ApiFuture, ApiResult, FileInfo, MemberStatus, SendOptions,
    TelegramApi,
};
use super::errors::{codes, ApiError};
use super::format::Html;
use super::keyboards::InlineKeyboard;
use super::LimitedBuffer;
use crate::i18n::Lang;

/// A [`TelegramApi`] method, for scripting errors and counting calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Method {
    /// [`TelegramApi::send_text`].
    SendText,
    /// [`TelegramApi::edit_text`].
    EditText,
    /// [`TelegramApi::answer_callback`].
    AnswerCallback,
    /// [`TelegramApi::get_chat_member`].
    GetChatMember,
    /// [`TelegramApi::send_document`].
    SendDocument,
    /// [`TelegramApi::set_my_commands`].
    SetMyCommands,
    /// [`TelegramApi::get_file_meta`] (`getFile`).
    GetFile,
    /// [`TelegramApi::download`].
    Download,
}

/// Download chunk size, so the limit is checked across chunks as in production.
const FAKE_DOWNLOAD_CHUNK: usize = 16 * 1024;

/// One request that reached the fake, successful or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    /// Called method.
    pub method: Method,
    /// Chat of the request, if any.
    pub chat: Option<ChatId>,
}

/// A message sent with [`TelegramApi::send_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    /// Target chat.
    pub chat: ChatId,
    /// Id assigned by the fake.
    pub message_id: MessageId,
    /// Rendered HTML as it would be sent.
    pub html: String,
    /// Visible text without markup.
    pub text: String,
    /// Markup and reply target.
    pub options: SendOptions,
}

/// An edit made with [`TelegramApi::edit_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedMessage {
    /// Chat of the message.
    pub chat: ChatId,
    /// Edited message.
    pub message_id: MessageId,
    /// New rendered HTML.
    pub html: String,
    /// New visible text.
    pub text: String,
    /// New keyboard (`None` removes it).
    pub keyboard: Option<InlineKeyboard>,
}

/// An answer given with [`TelegramApi::answer_callback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackAnswer {
    /// Answered query.
    pub query: CallbackQueryId,
    /// Notice text (already cut to 200 characters).
    pub text: Option<String>,
    /// Shown as an alert.
    pub alert: bool,
}

/// A file sent with [`TelegramApi::send_document`].
#[derive(Clone, PartialEq, Eq)]
pub struct SentDocument {
    /// Target chat.
    pub chat: ChatId,
    /// Id assigned by the fake.
    pub message_id: MessageId,
    /// File name.
    pub file_name: String,
    /// Content.
    pub bytes: Vec<u8>,
}

/// A command list set with [`TelegramApi::set_my_commands`].
#[derive(Clone, PartialEq, Eq)]
pub struct CommandsSet {
    /// Scope.
    pub scope: BotCommandScope,
    /// Language, if any.
    pub lang: Option<Lang>,
    /// Commands.
    pub commands: Vec<BotCommand>,
}

/// A file known to the fake.
struct FakeFile {
    /// Size returned by `getFile`.
    reported_size: u64,
    /// Server path returned by `getFile`.
    path: String,
    /// Content returned by `download`.
    bytes: Vec<u8>,
}

/// A scripted failure of a method.
struct Script {
    method: Method,
    chat: Option<ChatId>,
    error: ApiError,
    /// `None` — every call.
    remaining: Option<usize>,
}

/// Everything the fake recorded and was told to answer.
struct State {
    next_message_id: i32,
    calls: Vec<Call>,
    sent: Vec<SentMessage>,
    edits: Vec<EditedMessage>,
    answers: Vec<CallbackAnswer>,
    documents: Vec<SentDocument>,
    commands: Vec<CommandsSet>,
    members: HashMap<(ChatId, UserId), MemberStatus>,
    default_status: MemberStatus,
    scripts: Vec<Script>,
    /// Files by `file_id`.
    files: HashMap<String, FakeFile>,
    /// `file_id` by server path, for `download`.
    file_paths: HashMap<String, String>,
    /// Monotonic counter for unique server paths.
    next_file_path: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            next_message_id: 1,
            calls: Vec::new(),
            sent: Vec::new(),
            edits: Vec::new(),
            answers: Vec::new(),
            documents: Vec::new(),
            commands: Vec::new(),
            members: HashMap::new(),
            default_status: MemberStatus::Left,
            scripts: Vec::new(),
            files: HashMap::new(),
            file_paths: HashMap::new(),
            next_file_path: 0,
        }
    }
}

impl State {
    /// Logs the call and returns the scripted error, if any.
    fn call(&mut self, method: Method, chat: Option<ChatId>) -> ApiResult<()> {
        self.calls.push(Call { method, chat });
        let script = self.scripts.iter_mut().find(|script| {
            script.method == method
                && (script.chat.is_none() || script.chat == chat)
                && script.remaining != Some(0)
        });
        match script {
            Some(script) => {
                if let Some(remaining) = script.remaining.as_mut() {
                    *remaining = remaining.saturating_sub(1);
                }
                Err(script.error)
            }
            None => Ok(()),
        }
    }

    fn next_message_id(&mut self) -> MessageId {
        let id = MessageId(self.next_message_id);
        self.next_message_id = self.next_message_id.saturating_add(1);
        id
    }
}

/// Recording, scriptable [`TelegramApi`] for tests.
#[derive(Default)]
pub struct FakeTelegram {
    state: Mutex<State>,
}

impl FakeTelegram {
    /// Creates a fake with no scripted errors.
    pub fn new() -> Self {
        Self::default()
    }

    /// The fake in an `Arc`; keep a clone to inspect it.
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panicking test thread must not hide the recorded calls.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the `getChatMember` status of `user` in `chat`.
    pub fn set_member_status(&self, chat: ChatId, user: UserId, status: MemberStatus) {
        self.state().members.insert((chat, user), status);
    }

    /// Status for pairs without an explicit one (initially [`MemberStatus::Left`]).
    pub fn set_default_member_status(&self, status: MemberStatus) {
        self.state().default_status = status;
    }

    /// Fails the next `times` calls of `method` to `chat` (any if `None`); scripts match in order.
    pub fn fail_next(&self, method: Method, chat: Option<ChatId>, error: ApiError, times: usize) {
        self.state().scripts.push(Script {
            method,
            chat,
            error,
            remaining: Some(times),
        });
    }

    /// Fails every call of `method` to `chat` (any if `None`).
    pub fn fail_always(&self, method: Method, chat: Option<ChatId>, error: ApiError) {
        self.state().scripts.push(Script {
            method,
            chat,
            error,
            remaining: None,
        });
    }

    /// Registers a file reporting its real length.
    pub fn set_file(&self, file_id: &str, bytes: Vec<u8>) {
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.set_file_with_size(file_id, size, bytes);
    }

    /// Registers a file whose `getFile` size is `reported_size`, whatever the content.
    /// Re-registering a `file_id` makes its old path unknown.
    pub fn set_file_with_size(&self, file_id: &str, reported_size: u64, bytes: Vec<u8>) {
        let mut state = self.state();
        let path = format!("documents/file_{}.bin", state.next_file_path);
        state.next_file_path = state.next_file_path.saturating_add(1);
        state.file_paths.insert(path.clone(), file_id.to_owned());
        if let Some(old) = state.files.get(file_id).map(|file| file.path.clone()) {
            state.file_paths.remove(&old);
        }
        state.files.insert(
            file_id.to_owned(),
            FakeFile {
                reported_size,
                path,
                bytes,
            },
        );
    }

    /// Number of `getFile` requests.
    pub fn get_file_calls(&self) -> usize {
        self.call_count(Method::GetFile)
    }

    /// Number of download requests.
    pub fn download_calls(&self) -> usize {
        self.call_count(Method::Download)
    }

    /// Removes all scripted errors.
    fn clear_failures(&self) {
        self.state().scripts.clear();
    }

    /// All requests that reached the fake, in order.
    pub fn calls(&self) -> Vec<Call> {
        self.state().calls.clone()
    }

    /// Number of requests of `method`, successful or not.
    pub fn call_count(&self, method: Method) -> usize {
        self.state()
            .calls
            .iter()
            .filter(|call| call.method == method)
            .count()
    }

    /// Number of `getChatMember` requests.
    pub fn get_chat_member_calls(&self) -> usize {
        self.call_count(Method::GetChatMember)
    }

    /// Successfully sent messages, in order.
    pub fn sent(&self) -> Vec<SentMessage> {
        self.state().sent.clone()
    }

    /// Successfully sent messages to `chat`, in order.
    pub fn sent_to(&self, chat: ChatId) -> Vec<SentMessage> {
        self.state()
            .sent
            .iter()
            .filter(|message| message.chat == chat)
            .cloned()
            .collect()
    }

    /// Successful edits, in order.
    pub fn edits(&self) -> Vec<EditedMessage> {
        self.state().edits.clone()
    }

    /// Successful callback answers, in order.
    pub fn callback_answers(&self) -> Vec<CallbackAnswer> {
        self.state().answers.clone()
    }

    /// Successful callback answers to `query`.
    pub fn callback_answers_for(&self, query: &CallbackQueryId) -> Vec<CallbackAnswer> {
        self.state()
            .answers
            .iter()
            .filter(|answer| &answer.query == query)
            .cloned()
            .collect()
    }

    /// Successfully sent documents, in order.
    pub fn documents(&self) -> Vec<SentDocument> {
        self.state().documents.clone()
    }

    /// Successful `setMyCommands` calls, in order.
    pub fn commands(&self) -> Vec<CommandsSet> {
        self.state().commands.clone()
    }

    /// Forgets all recorded requests (scripts and statuses stay).
    pub fn clear_records(&self) {
        let mut state = self.state();
        state.calls.clear();
        state.sent.clear();
        state.edits.clear();
        state.answers.clear();
        state.documents.clear();
        state.commands.clear();
    }
}

impl fmt::Debug for FakeTelegram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `try_lock`: formatting must not deadlock if the caller holds the state.
        let mut debug = f.debug_struct("FakeTelegram");
        if let Ok(state) = self.state.try_lock() {
            debug
                .field("calls", &state.calls.len())
                .field("sent", &state.sent.len())
                .field("scripts", &state.scripts.len());
        }
        debug.finish_non_exhaustive()
    }
}

impl fmt::Debug for SentDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SentDocument")
            .field("chat", &self.chat)
            .field("message_id", &self.message_id)
            .field("file_name", &self.file_name)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

impl fmt::Debug for CommandsSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandsSet")
            .field("scope", &self.scope)
            .field("lang", &self.lang)
            .field("commands", &self.commands.len())
            .finish()
    }
}

// All work happens inside the returned future, like `TeloxideApi`: a future dropped unpolled
// records nothing and consumes no scripted failure.
impl TelegramApi for FakeTelegram {
    fn send_text<'a>(
        &'a self,
        chat: ChatId,
        text: &'a Html,
        options: SendOptions,
    ) -> ApiFuture<'a, MessageId> {
        Box::pin(async move {
            let result = check_text(text).and_then(|()| {
                let mut state = self.state();
                state.call(Method::SendText, Some(chat))?;
                let message_id = state.next_message_id();
                state.sent.push(SentMessage {
                    chat,
                    message_id,
                    html: text.render(),
                    text: text.plain_text(),
                    options,
                });
                Ok(message_id)
            });
            result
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
            let result = check_text(text).and_then(|()| {
                let mut state = self.state();
                state.call(Method::EditText, Some(chat))?;
                state.edits.push(EditedMessage {
                    chat,
                    message_id: message,
                    html: text.render(),
                    text: text.plain_text(),
                    keyboard,
                });
                Ok(())
            });
            result
        })
    }

    fn answer_callback<'a>(
        &'a self,
        query: &'a CallbackQueryId,
        text: Option<&'a str>,
        alert: bool,
    ) -> ApiFuture<'a, ()> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::AnswerCallback, None).map(|()| {
                    state.answers.push(CallbackAnswer {
                        query: query.clone(),
                        text: text.map(|text| truncate_callback_text(text).into_owned()),
                        alert,
                    });
                })
            };
            result
        })
    }

    fn get_chat_member(&self, chat: ChatId, user: UserId) -> ApiFuture<'_, MemberStatus> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::GetChatMember, Some(chat)).map(|()| {
                    state
                        .members
                        .get(&(chat, user))
                        .copied()
                        .unwrap_or(state.default_status)
                })
            };
            result
        })
    }

    fn send_document<'a>(
        &'a self,
        chat: ChatId,
        file_name: &'a str,
        bytes: Vec<u8>,
    ) -> ApiFuture<'a, MessageId> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::SendDocument, Some(chat)).map(|()| {
                    let message_id = state.next_message_id();
                    state.documents.push(SentDocument {
                        chat,
                        message_id,
                        file_name: file_name.to_owned(),
                        bytes,
                    });
                    message_id
                })
            };
            result
        })
    }

    fn set_my_commands<'a>(
        &'a self,
        scope: BotCommandScope,
        lang: Option<Lang>,
        commands: &'a [BotCommand],
    ) -> ApiFuture<'a, ()> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::SetMyCommands, None).map(|()| {
                    state.commands.push(CommandsSet {
                        scope,
                        lang,
                        commands: commands.to_vec(),
                    });
                })
            };
            result
        })
    }

    fn get_file_meta<'a>(&'a self, file_id: &'a FileId) -> ApiFuture<'a, FileInfo> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::GetFile, None).and_then(|()| {
                    state
                        .files
                        .get(&file_id.0)
                        .map(|file| FileInfo {
                            size: file.reported_size,
                            path: file.path.clone(),
                        })
                        .ok_or(ApiError::permanent(codes::BAD_FILE))
                })
            };
            result
        })
    }

    fn download<'a>(&'a self, path: &'a str, limit: u64) -> ApiFuture<'a, Vec<u8>> {
        Box::pin(async move {
            let result = {
                let mut state = self.state();
                state.call(Method::Download, None).and_then(|()| {
                    let file = state
                        .file_paths
                        .get(path)
                        .and_then(|file_id| state.files.get(file_id))
                        .ok_or(ApiError::permanent(codes::BAD_FILE))?;
                    let mut buffer = LimitedBuffer::new(limit);
                    for chunk in file.bytes.chunks(FAKE_DOWNLOAD_CHUNK) {
                        buffer.push(chunk)?;
                    }
                    Ok(buffer.into_bytes())
                })
            };
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::telegram::callback::CallbackData;
    use crate::telegram::errors::{codes, ChatGoneReason, ErrorKind};
    use crate::telegram::format::{split_message, MAX_MESSAGE_UTF16};
    use crate::telegram::SharedTelegram;

    const CHAT: ChatId = ChatId(-1001);
    const OTHER: ChatId = ChatId(-1002);
    const USER: UserId = UserId(42);

    #[tokio::test]
    async fn fake_records_sent_messages_with_options() {
        let fake = FakeTelegram::shared();
        let api: SharedTelegram = fake.clone();
        let text = Html::text("Привет, ").and(Html::bold("<Тест>"));
        let keyboard = InlineKeyboard::new().button("Меню", CallbackData::Menu);
        let first = api
            .send_text(CHAT, &text, SendOptions::new().keyboard(keyboard.clone()))
            .await
            .unwrap();
        let second = api
            .send_text(
                OTHER,
                &Html::text("x"),
                SendOptions::new().force_reply().reply_to(first),
            )
            .await
            .unwrap();
        assert_ne!(first, second);
        let sent = fake.sent_to(CHAT);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].html, "Привет, <b>&lt;Тест&gt;</b>");
        assert_eq!(sent[0].text, "Привет, <Тест>");
        assert_eq!(sent[0].message_id, first);
        assert_eq!(
            sent[0].options.markup,
            crate::telegram::api::Markup::Inline(keyboard)
        );
        assert_eq!(fake.sent().len(), 2);
        assert_eq!(fake.sent_to(OTHER)[0].options.reply_to, Some(first));
        assert_eq!(fake.call_count(Method::SendText), 2);
    }

    #[tokio::test]
    async fn fake_scripted_errors_per_chat_for_n_calls() {
        let fake = FakeTelegram::new();
        let retry = ApiError::retry_after(Duration::from_secs(5));
        fake.fail_next(Method::SendText, Some(CHAT), retry, 2);
        let text = Html::text("x");
        for _ in 0..2 {
            let error = fake
                .send_text(CHAT, &text, SendOptions::new())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::RetryAfter(Duration::from_secs(5)));
        }
        // Another chat is not affected, and the third call succeeds.
        assert!(fake
            .send_text(OTHER, &text, SendOptions::new())
            .await
            .is_ok());
        assert!(fake
            .send_text(CHAT, &text, SendOptions::new())
            .await
            .is_ok());
        assert_eq!(fake.call_count(Method::SendText), 4);
        assert_eq!(fake.sent().len(), 2);
    }

    #[tokio::test]
    async fn unpolled_future_records_nothing_and_keeps_script() {
        let fake = FakeTelegram::new();
        fake.fail_next(
            Method::SendText,
            Some(CHAT),
            ApiError::retry_after(Duration::from_secs(5)),
            1,
        );
        let text = Html::text("x");
        let query = CallbackQueryId("q".to_owned());
        // Created and dropped without a poll, as a losing `select!` branch.
        drop(fake.send_text(CHAT, &text, SendOptions::new()));
        drop(fake.edit_text(CHAT, MessageId(1), &text, None));
        drop(fake.answer_callback(&query, None, false));
        drop(fake.get_chat_member(CHAT, USER));
        drop(fake.send_document(CHAT, "a.json", vec![1]));
        drop(fake.set_my_commands(BotCommandScope::Default, None, &[]));
        let file_id = FileId("f".to_owned());
        drop(fake.get_file_meta(&file_id));
        drop(fake.download("documents/file_0.bin", 10));
        assert!(fake.calls().is_empty());
        assert!(fake.sent().is_empty());
        assert!(fake.edits().is_empty());
        assert!(fake.documents().is_empty());
        assert!(fake.commands().is_empty());
        assert!(fake.callback_answers_for(&query).is_empty());
        // The scripted failure is still there for the first real call.
        let error = fake
            .send_text(CHAT, &text, SendOptions::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::RetryAfter(Duration::from_secs(5)));
        assert_eq!(fake.call_count(Method::SendText), 1);
    }

    #[tokio::test]
    async fn fake_permanent_chat_gone_and_migrated() {
        let fake = FakeTelegram::new();
        fake.fail_always(
            Method::SendText,
            Some(CHAT),
            ApiError::chat_gone(ChatGoneReason::Blocked),
        );
        fake.fail_always(
            Method::SendText,
            Some(OTHER),
            ApiError::migrated(ChatId(-10_077)),
        );
        let text = Html::text("x");
        for _ in 0..3 {
            let error = fake
                .send_text(CHAT, &text, SendOptions::new())
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ChatGone(ChatGoneReason::Blocked));
        }
        let error = fake
            .send_text(OTHER, &text, SendOptions::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Migrated(ChatId(-10_077)));
        assert!(fake.sent().is_empty());
        fake.clear_failures();
        assert!(fake
            .send_text(CHAT, &text, SendOptions::new())
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn fake_counts_get_chat_member_and_scripts_roles() {
        let fake = FakeTelegram::new();
        fake.set_member_status(CHAT, USER, MemberStatus::Administrator);
        assert_eq!(
            fake.get_chat_member(CHAT, USER).await.unwrap(),
            MemberStatus::Administrator
        );
        assert_eq!(
            fake.get_chat_member(OTHER, USER).await.unwrap(),
            MemberStatus::Left
        );
        fake.set_default_member_status(MemberStatus::Member);
        assert_eq!(
            fake.get_chat_member(OTHER, USER).await.unwrap(),
            MemberStatus::Member
        );
        fake.fail_next(
            Method::GetChatMember,
            None,
            ApiError::transient(codes::NETWORK),
            1,
        );
        assert_eq!(
            fake.get_chat_member(CHAT, USER).await.unwrap_err().kind(),
            ErrorKind::Transient
        );
        assert_eq!(fake.get_chat_member_calls(), 4);
    }

    #[tokio::test]
    async fn fake_rejects_unsplit_long_text_without_a_call() {
        let fake = FakeTelegram::new();
        let long = Html::text(&"ж\n".repeat(MAX_MESSAGE_UTF16));
        let error = fake
            .send_text(CHAT, &long, SendOptions::new())
            .await
            .unwrap_err();
        assert_eq!(error.code(), codes::MESSAGE_TOO_LONG);
        let error = fake
            .send_text(CHAT, &Html::new(), SendOptions::new())
            .await
            .unwrap_err();
        assert_eq!(error.code(), codes::MESSAGE_TEXT_EMPTY);
        assert!(fake.calls().is_empty());
        for part in split_message(&long, MAX_MESSAGE_UTF16) {
            fake.send_text(CHAT, &part, SendOptions::new())
                .await
                .unwrap();
        }
        assert!(fake.sent().len() >= 2);
    }

    #[tokio::test]
    async fn fake_records_callback_answers_edits_documents_commands() {
        let fake = FakeTelegram::new();
        let query = CallbackQueryId("q1".to_owned());
        fake.answer_callback(&query, Some(&"a".repeat(300)), true)
            .await
            .unwrap();
        fake.answer_callback(&CallbackQueryId("q2".to_owned()), None, false)
            .await
            .unwrap();
        let answers = fake.callback_answers_for(&query);
        assert_eq!(answers.len(), 1);
        assert!(answers[0].alert);
        assert_eq!(answers[0].text.as_deref().map(str::len), Some(200));
        assert_eq!(fake.callback_answers().len(), 2);

        fake.edit_text(CHAT, MessageId(9), &Html::bold("new"), None)
            .await
            .unwrap();
        assert_eq!(fake.edits()[0].html, "<b>new</b>");
        assert_eq!(fake.edits()[0].message_id, MessageId(9));

        let id = fake
            .send_document(CHAT, "birthdays.csv", b"name,date\n".to_vec())
            .await
            .unwrap();
        assert_eq!(fake.documents()[0].message_id, id);
        assert_eq!(fake.documents()[0].file_name, "birthdays.csv");

        let commands = vec![BotCommand::new("help", "Справка")];
        fake.set_my_commands(BotCommandScope::AllGroupChats, Some(Lang::Ru), &commands)
            .await
            .unwrap();
        assert_eq!(fake.commands()[0].commands, commands);
        assert_eq!(fake.commands()[0].lang, Some(Lang::Ru));

        fake.fail_next(
            Method::AnswerCallback,
            None,
            ApiError::permanent(codes::INVALID_QUERY_ID),
            1,
        );
        assert!(fake.answer_callback(&query, None, false).await.is_err());
        assert_eq!(fake.call_count(Method::AnswerCallback), 3);

        fake.clear_records();
        assert!(fake.calls().is_empty());
        assert!(fake.sent().is_empty() && fake.edits().is_empty());
    }

    #[tokio::test]
    async fn fake_get_file_and_download_with_limit() {
        let fake = FakeTelegram::new();
        let content = vec![b'a'; 40 * 1024];
        fake.set_file("doc-1", content.clone());
        let meta = fake
            .get_file_meta(&FileId("doc-1".to_owned()))
            .await
            .unwrap();
        assert_eq!(meta.size, 40 * 1024);
        // The limit is inclusive and checked across several chunks.
        let bytes = fake.download(&meta.path, 40 * 1024).await.unwrap();
        assert_eq!(bytes, content);
        let error = fake.download(&meta.path, 40 * 1024 - 1).await.unwrap_err();
        assert_eq!(error.code(), crate::telegram::api::DOWNLOAD_LIMIT_EXCEEDED);
        assert_eq!(fake.get_file_calls(), 1);
        assert_eq!(fake.download_calls(), 2);
    }

    #[tokio::test]
    async fn fake_reports_scripted_size_and_unknown_files() {
        let fake = FakeTelegram::new();
        fake.set_file_with_size("doc-2", 5, vec![b'z'; 100]);
        let meta = fake
            .get_file_meta(&FileId("doc-2".to_owned()))
            .await
            .unwrap();
        assert_eq!(meta.size, 5);
        assert!(fake.download(&meta.path, 50).await.is_err());
        let error = fake
            .get_file_meta(&FileId("missing".to_owned()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), codes::BAD_FILE);
        assert_eq!(
            fake.download("documents/none.bin", 10)
                .await
                .unwrap_err()
                .code(),
            codes::BAD_FILE
        );
        fake.fail_next(
            Method::GetFile,
            None,
            ApiError::transient(codes::NETWORK),
            1,
        );
        assert_eq!(
            fake.get_file_meta(&FileId("doc-2".to_owned()))
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::Transient
        );
        assert_eq!(fake.get_file_calls(), 3);
        assert_eq!(fake.download_calls(), 2);
    }

    #[tokio::test]
    async fn fake_reregistered_file_gets_unique_path() {
        let fake = FakeTelegram::new();
        let meta = |id: &'static str| {
            let fake = &fake;
            async move { fake.get_file_meta(&FileId(id.to_owned())).await.unwrap() }
        };
        fake.set_file("a", b"first".to_vec());
        let old_a = meta("a").await;
        fake.set_file("a", b"second".to_vec());
        fake.set_file("b", b"other".to_vec());
        let new_a = meta("a").await;
        let b = meta("b").await;
        assert_ne!(new_a.path, b.path);
        assert_ne!(old_a.path, new_a.path);
        assert_eq!(fake.download(&new_a.path, 100).await.unwrap(), b"second");
        assert_eq!(fake.download(&b.path, 100).await.unwrap(), b"other");
        assert_eq!(
            fake.download(&old_a.path, 100).await.unwrap_err().code(),
            codes::BAD_FILE
        );
    }
}
