//! Import and export of files.
//!
//! An import is a waiting dialog, a preview and a confirmation whose button
//! carries the dialog's nonce. The declared size is checked before
//! `getFile`, and no lock or transaction is held while the file travels.
//! The confirmed import is written in one transaction with the quota check,
//! all or nothing. Nothing here logs file contents, names or paths.

use chrono::{DateTime, Utc};
use teloxide::types::{ChatId, Document, Message};

use crate::auth::Actor;
use crate::dialog::{self, Dialog, ImportRow};
use crate::domain::Limits;
use crate::error::{AppError, UserError};
use crate::handlers::callbacks::{self, Checked, Press};
use crate::handlers::flows::{add, help};
use crate::handlers::messages::{self, Content, DialogInput};
use crate::handlers::Ctx;
use crate::i18n::{self, Key, Lang};
use crate::services::birthdays::ChatTarget;
use crate::services::files::{
    self, ConfirmOutcome, FileError, ParseError, ParsedFile, Preview, RowPosition, RowProblem,
    RowReject,
};
use crate::storage::{Storage, Transaction};
use crate::telegram::callback::ExportFormat;
use crate::telegram::{CallbackData, Html, InlineButton, InlineKeyboard, SendOptions};

/// Most rejection reasons listed in the preview.
const MAX_REASONS_SHOWN: usize = 20;

// --- entry points -----------------------------------------------------------

/// Buttons of this flow after the router's checks.
///
/// # Errors
///
/// Storage and Telegram failures; [`UserError::StaleButton`] for a button
/// of another flow or a confirmation without a matched dialog.
pub async fn handle_button<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    data: CallbackData,
    checked: Checked,
) -> Result<(), AppError> {
    match data {
        CallbackData::ImportExport => show_screen(ctx, press).await,
        CallbackData::Export(format) => {
            if !send_export(ctx, press.chat, format).await? {
                ctx.refuse(Key::ExportEmpty, &[]).await;
            }
            Ok(())
        }
        CallbackData::Import => {
            let prompt = import_prompt(ctx.lang().await, ctx);
            callbacks::start_button_dialog(ctx, press, Dialog::ImportWait, &prompt)
                .await
                .map(|_| ())
        }
        CallbackData::ImportTemplate => send_template(ctx, press.chat).await,
        CallbackData::ImportConfirm { .. } => confirm(ctx, press, checked).await,
        _ => Err(AppError::User(UserError::StaleButton)),
    }
}

/// `/import`: opens the waiting dialog and sends the prompt.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn handle_import_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<(), AppError> {
    let prompt = import_prompt(ctx.lang().await, ctx);
    messages::start_dialog(ctx, message, actor, Dialog::ImportWait, &prompt)
        .await
        .map(|_| ())
}

/// `/addmany` (v1 alias): `/import`, then the one-time alias hint.
///
/// # Errors
///
/// As [`handle_import_command`].
pub async fn handle_addmany_alias<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
    actor: &Actor,
) -> Result<(), AppError> {
    handle_import_command(ctx, message, actor).await?;
    help::alias_hint_once(ctx, message.chat.id).await
}

/// `/file` (v1 alias): the import template, then the one-time alias hint.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn handle_file_alias<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
) -> Result<(), AppError> {
    send_template(ctx, message.chat.id).await?;
    help::alias_hint_once(ctx, message.chat.id).await
}

/// `/export`: asks for the format; in a group as a reply to the command.
///
/// # Errors
///
/// Telegram failures.
pub async fn handle_export_command<S: Storage>(
    ctx: &Ctx<S>,
    message: &Message,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let keyboard = InlineKeyboard::new().row([
        button(
            lang,
            Key::IoExportJsonButton,
            CallbackData::Export(ExportFormat::Json),
        ),
        button(
            lang,
            Key::IoExportCsvButton,
            CallbackData::Export(ExportFormat::Csv),
        ),
    ]);
    let text = Html::text(&i18n::t(lang, Key::ExportChoose, &[]));
    send_html(
        ctx,
        message.chat.id,
        &text,
        SendOptions::new().keyboard(keyboard).reply_to(message.id),
    )
    .await
}

/// Input of the import dialogs: a document while waiting is imported up to
/// the preview; anything else gets a "send a file" hint.
///
/// # Errors
///
/// Storage and Telegram failures.
pub async fn handle_input<S: Storage>(
    ctx: &Ctx<S>,
    input: DialogInput<'_>,
) -> Result<(), AppError> {
    match (&input.dialog.dialog, input.content) {
        (Dialog::ImportWait, Content::Document(document)) => {
            receive_file(ctx, &input, document).await
        }
        (Dialog::ImportWait, Content::Text(_) | Content::Other) => {
            let text = Html::text(&ctx.text(Key::ImportWaitingFile, &[]).await);
            reply(ctx, input.message, &text).await
        }
        _ => Ok(()),
    }
}

// --- screen -------------------------------------------------------------------

/// Text of the import/export screen.
fn screen_text(lang: Lang, max_rows: u32, max_kib: u64) -> Html {
    Html::bold(&i18n::t(lang, Key::IoTitle, &[])).line(Html::text(&i18n::t(
        lang,
        Key::IoDescription,
        &[
            ("rows", &max_rows.to_string()),
            ("kib", &max_kib.to_string()),
        ],
    )))
}

/// Keyboard of the import/export screen.
fn screen_keyboard(lang: Lang) -> InlineKeyboard {
    InlineKeyboard::new()
        .row([
            button(lang, Key::IoImportButton, CallbackData::Import),
            button(lang, Key::IoTemplateButton, CallbackData::ImportTemplate),
        ])
        .row([
            button(
                lang,
                Key::IoExportJsonButton,
                CallbackData::Export(ExportFormat::Json),
            ),
            button(
                lang,
                Key::IoExportCsvButton,
                CallbackData::Export(ExportFormat::Csv),
            ),
        ])
        .row([button(lang, Key::BackToMenu, CallbackData::Menu)])
}

async fn show_screen<S: Storage>(ctx: &Ctx<S>, press: &Press<'_>) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let limits = ctx.deps.files.limits();
    let text = screen_text(lang, limits.max_import_rows, max_kib(ctx));
    callbacks::show_screen(ctx, press, &text, screen_keyboard(lang)).await
}

fn button(lang: Lang, key: Key, data: CallbackData) -> InlineButton {
    InlineButton::new(i18n::t(lang, key, &[]), data)
}

fn max_kib<S: Storage>(ctx: &Ctx<S>) -> u64 {
    limit_kib(ctx.deps.files.limits().max_import_file_bytes)
}

fn import_prompt<S: Storage>(lang: Lang, ctx: &Ctx<S>) -> Html {
    Html::text(&i18n::t(
        lang,
        Key::ImportPrompt,
        &[("kib", &max_kib(ctx).to_string())],
    ))
}

// --- sending ------------------------------------------------------------------

async fn send_html<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    text: &Html,
    options: SendOptions,
) -> Result<(), AppError> {
    ctx.deps
        .telegram
        .send_text(chat, text, options)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.io.send", error))
}

/// Replies to the user's message (in a group the reply attributes the answer).
async fn reply<S: Storage>(ctx: &Ctx<S>, message: &Message, text: &Html) -> Result<(), AppError> {
    send_html(
        ctx,
        message.chat.id,
        text,
        SendOptions::new().reply_to(message.id),
    )
    .await
}

async fn send_document<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    file: files::ExportFile,
) -> Result<(), AppError> {
    ctx.deps
        .telegram
        .send_document(chat, file.file_name, file.bytes)
        .await
        .map(|_| ())
        .map_err(|error| AppError::internal("flows.io.send_document", error))
}

/// Sends the export file of `chat` in `format`; `false` if the chat has no
/// records.
async fn send_export<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    format: ExportFormat,
) -> Result<bool, AppError> {
    let file = ctx
        .deps
        .files
        .export(chat.0, format, ctx.deps.clock.now_utc())
        .await?;
    match file {
        Some(file) => {
            send_document(ctx, chat, file).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// The template file and its explanation.
async fn send_template<S: Storage>(ctx: &Ctx<S>, chat: ChatId) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    send_document(ctx, chat, files::build_template(lang)?).await?;
    let text = Html::text(&i18n::t(lang, Key::ImportTemplateHint, &[]));
    send_html(ctx, chat, &text, SendOptions::new()).await
}

// --- import -------------------------------------------------------------------

/// Imports a document up to the preview, or rejects it with an
/// explanation while the dialog keeps waiting.
async fn receive_file<S: Storage>(
    ctx: &Ctx<S>,
    input: &DialogInput<'_>,
    document: &Document,
) -> Result<(), AppError> {
    let lang = ctx.lang().await;
    let message = input.message;
    let limits = *ctx.deps.files.limits();
    let Some(parsed) = read_document(ctx, lang, message, document, &limits).await? else {
        return Ok(());
    };
    let now = ctx.deps.clock.now_utc();
    let preview = ctx
        .deps
        .files
        .preview(message.chat.id.0, &parsed, now)
        .await?;
    let mut text = preview_text(lang, &preview);
    if preview.rows.is_empty() {
        text = text.line(Html::text(&i18n::t(lang, Key::ImportNothing, &[])));
        return reply(ctx, message, &text).await;
    }
    if !preview.is_within_quota() {
        let incoming = preview.rows.len().to_string();
        text = text.line(Html::text(&quota_text(
            lang,
            preview.current,
            &incoming,
            preview.limit,
        )));
        return reply(ctx, message, &text).await;
    }
    offer_confirmation(ctx, input, lang, text, preview.rows, now, &limits).await
}

/// Downloads, recognises and parses `document`; `None` when it was rejected
/// and the user already got the explanation.
async fn read_document<S: Storage>(
    ctx: &Ctx<S>,
    lang: Lang,
    message: &Message,
    document: &Document,
    limits: &Limits,
) -> Result<Option<ParsedFile>, AppError> {
    let bytes =
        match files::download_document(ctx.deps.telegram.as_ref(), &document.file, limits).await {
            Ok(bytes) => bytes,
            Err(FileError::TooLarge { max_bytes }) => {
                tracing::debug!(
                    event = "file_import_rejected",
                    error_code = "file_too_large",
                    "import file rejected: file too large"
                );
                reply(ctx, message, &too_large_text(lang, max_bytes)).await?;
                return Ok(None);
            }
            Err(error) => return Err(AppError::from_file(error)),
        };
    let mime = document.mime_type.as_ref().map(|mime| mime.essence_str());
    let Some(kind) = files::detect_kind(document.file_name.as_deref(), mime, &bytes) else {
        tracing::debug!(
            event = "file_import_rejected",
            error_code = "file_unknown_format",
            "import file rejected: unknown format"
        );
        let text = Html::text(&i18n::t(lang, Key::ImportBadFormat, &[]));
        reply(ctx, message, &text).await?;
        return Ok(None);
    };
    match files::parse_file(kind, &bytes, limits.max_import_rows) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(error) => {
            tracing::debug!(
                event = "file_import_rejected",
                error_code = error.code(),
                "import file rejected: file cannot be parsed"
            );
            reply(ctx, message, &Html::text(&parse_error_text(lang, &error))).await?;
            Ok(None)
        }
    }
}

/// Moves the dialog to [`Dialog::ImportConfirm`] with `rows` and sends the
/// preview.
async fn offer_confirmation<S: Storage>(
    ctx: &Ctx<S>,
    input: &DialogInput<'_>,
    lang: Lang,
    text: Html,
    rows: Vec<ImportRow>,
    now: DateTime<Utc>,
    limits: &Limits,
) -> Result<(), AppError> {
    let message = input.message;
    let count = rows.len();
    let next = Dialog::ImportConfirm { rows };
    let advanced = async {
        let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
        let active = dialog::advance(&mut tx, &input.dialog, next, None, ctx.deps.dialog_ttl, now)
            .await
            .map_err(AppError::from_dialog)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        Ok::<_, AppError>(active)
    };
    let active = match advanced.await {
        Ok(active) => active,
        Err(AppError::Internal(internal)) if internal.context() == "dialog.payload_too_large" => {
            return reply(
                ctx,
                message,
                &too_large_text(lang, limits.max_import_file_bytes),
            )
            .await;
        }
        Err(error) => return Err(error),
    };
    let keyboard = InlineKeyboard::new().row([
        InlineButton::new(
            i18n::t(
                lang,
                Key::ImportConfirmButton,
                &[("count", &count.to_string())],
            ),
            CallbackData::ImportConfirm {
                nonce: active.nonce,
            },
        ),
        button(lang, Key::ButtonCancel, CallbackData::Cancel),
    ]);
    send_html(
        ctx,
        message.chat.id,
        &text,
        SendOptions::new().keyboard(keyboard).reply_to(message.id),
    )
    .await
}

/// `v1:imp:ok:<nonce>`: takes the import rate limit, then saves the rows.
async fn confirm<S: Storage>(
    ctx: &Ctx<S>,
    press: &Press<'_>,
    checked: Checked,
) -> Result<(), AppError> {
    let Some(dialog) = checked.dialog else {
        return Err(AppError::User(UserError::StaleButton));
    };
    if let Err(limited) = ctx.deps.rate_limit.check_import(press.chat) {
        let seconds = limited.retry_after_secs().to_string();
        ctx.refuse(Key::ImportRateLimited, &[("seconds", &seconds)])
            .await;
        return Ok(());
    }
    let presser = press.presser();
    let target = ChatTarget {
        chat_id: press.chat.0,
        kind: press.kind.into(),
        language_code: presser.language_code.as_deref(),
    };
    let outcome = match ctx
        .deps
        .files
        .confirm(
            &target,
            press.presser_id(),
            &dialog,
            ctx.deps.clock.now_utc(),
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(AppError::User(UserError::DialogExpired)) => {
            // Used by a concurrent press or cancelled meanwhile.
            ctx.refuse(Key::ButtonExpired, &[]).await;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let lang = ctx.lang().await;
    match outcome {
        ConfirmOutcome::Imported {
            count,
            auto_enabled,
        } => {
            let text = Html::text(&i18n::t(
                lang,
                Key::ImportDone,
                &[("count", &count.to_string())],
            ));
            callbacks::show_screen(ctx, press, &text, InlineKeyboard::new()).await?;
            if let Some(enabled) = auto_enabled {
                let text = Html::text(&add::auto_enabled_text(lang, enabled));
                send_html(ctx, press.chat, &text, SendOptions::new()).await?;
            }
            Ok(())
        }
        ConfirmOutcome::QuotaExceeded {
            current,
            incoming,
            limit,
        } => {
            let text = Html::text(&quota_text(lang, current, &incoming.to_string(), limit));
            callbacks::show_screen(ctx, press, &text, InlineKeyboard::new()).await
        }
    }
}

// --- texts --------------------------------------------------------------------

/// The file size limit in whole KiB, rounded down so "the file is larger
/// than N KiB" is true for every rejected file. A limit under 1 KiB shows 0.
pub fn limit_kib(max_bytes: u64) -> u64 {
    max_bytes / 1024
}

/// The refusal of a file over the limit.
fn too_large_text(lang: Lang, max_bytes: u64) -> Html {
    Html::text(&i18n::t(
        lang,
        Key::ImportFileTooLarge,
        &[("kib", &limit_kib(max_bytes).to_string())],
    ))
}

/// The refusal of an import that does not fit the chat's record limit.
fn quota_text(lang: Lang, current: u64, incoming: &str, limit: u32) -> String {
    i18n::t(
        lang,
        Key::ImportQuotaExceeded,
        &[
            ("current", &current.to_string()),
            ("incoming", incoming),
            ("limit", &limit.to_string()),
        ],
    )
}

/// Text of a file-level error.
fn parse_error_text(lang: Lang, error: &ParseError) -> String {
    match error {
        ParseError::NotUtf8 => i18n::t(lang, Key::ImportNotUtf8, &[]),
        ParseError::JsonSyntax { line, column } => i18n::t(
            lang,
            Key::ImportJsonSyntax,
            &[("line", &line.to_string()), ("column", &column.to_string())],
        ),
        ParseError::JsonUnknownField { path } => {
            i18n::t(lang, Key::ImportJsonUnknownField, &[("path", path)])
        }
        ParseError::JsonMissingField { path } => {
            i18n::t(lang, Key::ImportJsonMissingField, &[("path", path)])
        }
        ParseError::JsonInvalidValue { path } => {
            i18n::t(lang, Key::ImportJsonInvalidValue, &[("path", path)])
        }
        ParseError::CsvHeader => i18n::t(lang, Key::ImportCsvHeader, &[]),
        ParseError::CsvUnknownColumn { column } => {
            i18n::t(lang, Key::ImportCsvUnknownColumn, &[("column", column)])
        }
        ParseError::CsvDuplicateColumn { column } => {
            i18n::t(lang, Key::ImportCsvDuplicateColumn, &[("column", column)])
        }
        ParseError::CsvSyntax { line } => {
            i18n::t(lang, Key::ImportCsvSyntax, &[("line", &line.to_string())])
        }
        ParseError::TooManyRows { max } => {
            i18n::t(lang, Key::ImportTooManyRows, &[("max", &max.to_string())])
        }
    }
}

fn problem_text(lang: Lang, problem: &RowProblem) -> String {
    match problem {
        RowProblem::NameEmpty => i18n::t(lang, Key::ImportReasonNameEmpty, &[]),
        RowProblem::NameTooLong => i18n::t(lang, Key::ImportReasonNameTooLong, &[]),
        RowProblem::NameChars => i18n::t(lang, Key::ImportReasonNameChars, &[]),
        RowProblem::DateEmpty => i18n::t(lang, Key::ImportReasonDateEmpty, &[]),
        RowProblem::DateInvalid { shown } => {
            i18n::t(lang, Key::ImportReasonDateInvalid, &[("date", shown)])
        }
        RowProblem::YearInvalid { shown } => {
            i18n::t(lang, Key::ImportReasonYearInvalid, &[("year", shown)])
        }
        RowProblem::UsernameInvalid => i18n::t(lang, Key::ImportReasonUsername, &[]),
        RowProblem::NoteInvalid => i18n::t(lang, Key::ImportReasonNote, &[]),
        RowProblem::Columns => i18n::t(lang, Key::ImportReasonColumns, &[]),
    }
}

/// One line of the rejection report: «строка 7: некорректная дата 31.02».
fn reject_text(lang: Lang, reject: &RowReject) -> String {
    let reason = problem_text(lang, &reject.problem);
    match reject.position {
        RowPosition::Line(line) => i18n::t(
            lang,
            Key::ImportRejectLine,
            &[("line", &line.to_string()), ("reason", &reason)],
        ),
        RowPosition::Record(number) => i18n::t(
            lang,
            Key::ImportRejectRecord,
            &[("number", &number.to_string()), ("reason", &reason)],
        ),
    }
}

/// The import preview. Every value from the file goes through the escaping
/// builder, so file contents cannot inject markup.
fn preview_text(lang: Lang, preview: &Preview) -> Html {
    let mut text = Html::text(&i18n::t(
        lang,
        Key::ImportPreview,
        &[
            ("added", &preview.rows.len().to_string()),
            ("duplicates", &preview.duplicates.to_string()),
            ("rejected", &preview.rejected.len().to_string()),
        ],
    ));
    if !preview.ignored_fields.is_empty() {
        text = text.line(Html::text(&i18n::t(
            lang,
            Key::ImportIgnoredFields,
            &[("fields", &preview.ignored_fields.join(", "))],
        )));
    }
    if !preview.rejected.is_empty() {
        let shown = preview.rejected.len().min(MAX_REASONS_SHOWN);
        text = text.line(Html::text(&i18n::t(
            lang,
            Key::ImportReasonsHeader,
            &[("count", &shown.to_string())],
        )));
        for reject in preview.rejected.iter().take(MAX_REASONS_SHOWN) {
            text = text.line(Html::text(&reject_text(lang, reject)));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use teloxide::types::{CallbackQuery, Update, UpdateKind, UserId};

    use super::*;
    use crate::auth::actor::actor_from_message;
    use crate::auth::ChatKind;
    use crate::dialog::{DialogKey, Lookup};
    use crate::handlers::guard;
    use crate::handlers::testkit::*;
    use crate::logging::LogFormat;
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::fake::Method;
    use crate::telegram::{api::Markup, MemberStatus};

    const OWNER: u64 = 5_151;
    const OTHER: u64 = 5_152;
    const GROUP: i64 = -100_515;
    const ADMIN: u64 = 5_153;

    fn owner_chat() -> ChatId {
        ChatId(i64::try_from(OWNER).unwrap())
    }

    #[test]
    fn limit_kib_is_the_same_on_every_path_and_rounds_down() {
        // 300 000 B = 292.97 KiB: both refusals say 292, and a file of
        // 300 010 B is indeed larger than 292 KiB.
        let max_bytes = 300_000;
        assert_eq!(limit_kib(max_bytes), 292);
        for lang in Lang::ALL {
            let direct = too_large_text(lang, max_bytes).plain_text();
            let shared =
                crate::handlers::user_error_text(lang, UserError::FileTooLarge { max_bytes })
                    .unwrap();
            assert_eq!(direct, shared, "{lang}");
            assert!(
                direct.contains("292") && !direct.contains("293"),
                "{direct}"
            );
        }
        assert_eq!(limit_kib(256 * 1024), 256);
        assert_eq!(limit_kib(500), 0);
    }

    fn owner_key() -> DialogKey {
        DialogKey::user(owner_chat().0, i64::try_from(OWNER).unwrap())
    }

    fn message_of(update: &Update) -> Message {
        match &update.kind {
            UpdateKind::Message(message) => message.clone(),
            _ => panic!("not a message"),
        }
    }

    fn query_of(update: &Update) -> CallbackQuery {
        match &update.kind {
            UpdateKind::CallbackQuery(query) => query.clone(),
            _ => panic!("not a callback query"),
        }
    }

    fn text(key: Key) -> String {
        i18n::t(Lang::Ru, key, &[])
    }

    /// A document message (synthetic file id and name).
    fn document(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
        file_id: &str,
        file_name: &str,
        size: usize,
    ) -> Update {
        let mut json = message_json(update_id, chat, from);
        json["document"] = document_json(file_id, &format!("u-{file_id}"), file_name, size);
        wrap(update_id, json)
    }

    async fn run_command<F, Fut>(h: &Harness, update: Update, body: F)
    where
        F: FnOnce(Ctx<SqliteStorage>, Message) -> Fut,
        Fut: std::future::Future<Output = Result<(), AppError>>,
    {
        let message = message_of(&update);
        guard(&update, &h.deps, |ctx| body(ctx, message))
            .await
            .unwrap();
    }

    /// Sends a document as input of the owner's live dialog.
    async fn send_file(h: &Harness, update_id: u32, file_id: &str, name: &str, bytes: Vec<u8>) {
        let size = bytes.len();
        h.fake.set_file(file_id, bytes);
        let update = document(update_id, private(OWNER), user(OWNER), file_id, name, size);
        input(h, update).await;
    }

    async fn input(h: &Harness, update: Update) {
        let Lookup::Active(active) = h.dialog(owner_key()).await else {
            panic!("no live dialog");
        };
        run_command(h, update, |ctx, message| async move {
            let input = DialogInput {
                dialog: active,
                message: &message,
                content: Content::of(&message),
                actor: actor_from_message(&message),
            };
            handle_input(&ctx, input).await
        })
        .await;
    }

    /// Presses `data` as `from` under a bot message in `chat`; confirmation
    /// buttons are matched with the dialog as the router does.
    async fn press(
        h: &Harness,
        update_id: u32,
        chat: ChatId,
        kind: ChatKind,
        from: u64,
        data: &str,
    ) {
        let chat_json = if kind == ChatKind::Private {
            private(from)
        } else {
            group(chat.0)
        };
        let update = callback(update_id, chat_json, from, data);
        let query = query_of(&update);
        let data = CallbackData::decode(data).unwrap();
        guard(&update, &h.deps, |ctx| async move {
            let press = Press::new(&query, chat, kind);
            let mut checked = Checked::default();
            if let Some(request) = callbacks::confirmation_request(&data) {
                match callbacks::resolve_confirmation(&ctx, &press, &request).await? {
                    Some(dialog) => checked.dialog = Some(dialog),
                    None => return Ok(()),
                }
            }
            handle_button(&ctx, &press, data, checked).await
        })
        .await
        .unwrap();
    }

    fn alerts(h: &Harness, update_id: u32) -> Vec<String> {
        h.fake
            .callback_answers_for(&teloxide::types::CallbackQueryId(format!("cbq{update_id}")))
            .into_iter()
            .filter(|a| a.alert)
            .filter_map(|a| a.text)
            .collect()
    }

    async fn start_import(h: &Harness) {
        run_command(
            h,
            message(1, private(OWNER), user(OWNER), "/import"),
            |ctx, message| async move {
                let actor = actor_from_message(&message);
                handle_import_command(&ctx, &message, &actor).await
            },
        )
        .await;
    }

    fn confirm_data(h: &Harness) -> String {
        let last = h.fake.sent().last().cloned().unwrap();
        let Markup::Inline(keyboard) = last.options.markup else {
            panic!("no inline keyboard");
        };
        keyboard.rows()[0][0].data().encode()
    }

    const CSV_3_OK_2_BAD: &str = "name,date\nПервый Персонаж,01.01\nВторой Персонаж,31.02\n\
                                  Третий Персонаж,03.03\n@bad,04.04\nЧетвёртый Персонаж,05.05\n";

    // --- screen ----------------------------------------------------------

    #[test]
    fn io_screen_has_import_template_exports_and_back() {
        let keyboard = screen_keyboard(Lang::Ru);
        let data: Vec<Vec<String>> = keyboard
            .rows()
            .iter()
            .map(|row| row.iter().map(|b| b.data().encode()).collect())
            .collect();
        assert_eq!(
            data,
            [
                vec!["v1:imp".to_owned(), "v1:imp:tpl".to_owned()],
                vec!["v1:exp:json".to_owned(), "v1:exp:csv".to_owned()],
                vec!["v1:menu".to_owned()],
            ]
        );
        let text = screen_text(Lang::En, 500, 256).plain_text();
        assert!(text.contains("500") && text.contains("256"), "{text}");
    }

    #[tokio::test]
    async fn io_button_edits_the_message_into_the_screen() {
        let h = Harness::new().await;
        press(&h, 2, owner_chat(), ChatKind::Private, OWNER, "v1:io").await;
        let edits = h.fake.edits();
        assert_eq!(edits.len(), 1);
        assert!(edits[0].text.starts_with(&text(Key::IoTitle)));
        assert_eq!(edits[0].keyboard, Some(screen_keyboard(Lang::Ru)));
    }

    // --- import ----------------------------------------------------------

    #[tokio::test]
    async fn import_command_opens_waiting_dialog_with_prompt() {
        let h = Harness::new().await;
        start_import(&h).await;
        let Lookup::Active(active) = h.dialog(owner_key()).await else {
            panic!("no dialog");
        };
        assert_eq!(active.dialog, Dialog::ImportWait);
        let sent = h.fake.sent_to(owner_chat());
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].text,
            i18n::t(Lang::Ru, Key::ImportPrompt, &[("kib", "256")])
        );
        // Opening the dialog changes neither records nor reminders.
        assert_eq!(
            h.chat_row(owner_chat().0)
                .await
                .unwrap()
                .notifications_enabled,
            None
        );
    }

    #[tokio::test]
    async fn import_button_opens_dialog_in_group_with_force_reply() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        press(&h, 2, ChatId(GROUP), ChatKind::Supergroup, ADMIN, "v1:imp").await;
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let Lookup::Active(active) = h.dialog(key).await else {
            panic!("no dialog");
        };
        assert_eq!(active.dialog, Dialog::ImportWait);
        assert!(active.prompt_message_id.is_some());
        let sent = h.fake.sent_to(ChatId(GROUP));
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].options.markup, Markup::ForceReply);
    }

    #[tokio::test]
    async fn file_300_kib_rejected_without_get_file() {
        let h = Harness::new().await;
        start_import(&h).await;
        let update = document(2, private(OWNER), user(OWNER), "big", "b.csv", 300 * 1024);
        input(&h, update).await;
        assert_eq!(h.fake.get_file_calls(), 0);
        assert_eq!(h.fake.call_count(Method::GetFile), 0);
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(
            last.text,
            i18n::t(Lang::Ru, Key::ImportFileTooLarge, &[("kib", "256")])
        );
        // Still waiting for a (smaller) file.
        assert!(matches!(
            h.dialog(owner_key()).await,
            Lookup::Active(ref a) if a.dialog == Dialog::ImportWait
        ));
    }

    #[tokio::test]
    async fn preview_then_confirm_imports_exactly_three() {
        let h = Harness::new().await;
        start_import(&h).await;
        send_file(&h, 2, "f1", "list.csv", CSV_3_OK_2_BAD.as_bytes().to_vec()).await;
        let preview = h.fake.sent().last().cloned().unwrap();
        let expected = [
            i18n::t(
                Lang::Ru,
                Key::ImportPreview,
                &[("added", "3"), ("duplicates", "0"), ("rejected", "2")],
            ),
            i18n::t(Lang::Ru, Key::ImportReasonsHeader, &[("count", "2")]),
        ];
        for line in expected {
            assert!(preview.text.contains(&line), "{}", preview.text);
        }
        assert!(preview.text.contains("31.02"), "{}", preview.text);
        let reason = i18n::t(Lang::Ru, Key::ImportReasonDateInvalid, &[("date", "31.02")]);
        assert!(
            preview.text.contains(&i18n::t(
                Lang::Ru,
                Key::ImportRejectLine,
                &[("line", "3"), ("reason", &reason)]
            )),
            "{}",
            preview.text
        );
        let Lookup::Active(active) = h.dialog(owner_key()).await else {
            panic!("no dialog");
        };
        let Dialog::ImportConfirm { rows } = &active.dialog else {
            panic!("not confirming");
        };
        assert_eq!(rows.len(), 3);
        let data = confirm_data(&h);
        assert_eq!(data, format!("v1:imp:ok:{}", active.nonce.as_str()));
        assert_eq!(
            h.count("birthdays").await,
            0,
            "nothing before the confirmation"
        );

        press(&h, 3, owner_chat(), ChatKind::Private, OWNER, &data).await;
        assert_eq!(h.count("birthdays").await, 3);
        assert_eq!(h.count("change_log").await, 1);
        assert!(matches!(h.dialog(owner_key()).await, Lookup::None));
        let edit = h.fake.edits().last().cloned().unwrap();
        assert_eq!(
            edit.text,
            i18n::t(Lang::Ru, Key::ImportDone, &[("count", "3")])
        );
        // The first records switch reminders on, with the message.
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(
            last.text,
            i18n::t(
                Lang::Ru,
                Key::SettingsEnabledNotice,
                &[("time", "10:00"), ("timezone", "Europe/Moscow")]
            )
        );
        assert_eq!(
            h.chat_row(owner_chat().0)
                .await
                .unwrap()
                .notifications_enabled,
            Some(true)
        );
        press(&h, 4, owner_chat(), ChatKind::Private, OWNER, &data).await;
        assert_eq!(h.count("birthdays").await, 3);
        assert_eq!(alerts(&h, 4), [text(Key::ButtonExpired)]);
    }

    #[tokio::test]
    async fn over_quota_preview_has_no_confirm_button() {
        let mut h = Harness::new().await;
        let small = Limits {
            max_birthdays_per_chat: 2,
            ..Limits::default()
        };
        h.deps.files = files::FileService::new(h.deps.db.clone(), small, h.deps.chat_defaults);
        start_import(&h).await;
        send_file(&h, 2, "f1", "list.csv", CSV_3_OK_2_BAD.as_bytes().to_vec()).await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(last.options.markup, Markup::None);
        assert!(last.text.contains(&i18n::t(
            Lang::Ru,
            Key::ImportQuotaExceeded,
            &[("current", "0"), ("incoming", "3"), ("limit", "2")]
        )));
        assert_eq!(h.count("birthdays").await, 0);
        assert!(matches!(
            h.dialog(owner_key()).await,
            Lookup::Active(ref a) if a.dialog == Dialog::ImportWait
        ));
    }

    #[tokio::test]
    async fn file_from_another_user_is_ignored() {
        let h = Harness::new().await;
        h.fake
            .set_member_status(ChatId(GROUP), UserId(ADMIN), MemberStatus::Administrator);
        press(&h, 2, ChatId(GROUP), ChatKind::Supergroup, ADMIN, "v1:imp").await;
        let key = DialogKey::user(GROUP, i64::try_from(ADMIN).unwrap());
        let Lookup::Active(active) = h.dialog(key).await else {
            panic!("no dialog");
        };
        let prompt = active.prompt_message_id.unwrap();
        h.fake.set_file("f1", CSV_3_OK_2_BAD.as_bytes().to_vec());
        let sent_before = h.fake.sent().len();
        // Another user's file reply never reaches the owner's dialog.
        let mut json = message_json(3, group(GROUP), user(OTHER));
        json["document"] = document_json("f1", "u-f1", "x.csv", 10);
        json["reply_to_message"] = prompt_json(prompt.0, group(GROUP), bot_user());
        h.run(wrap(3, json)).await;
        assert_eq!(h.fake.get_file_calls(), 0);
        assert_eq!(h.fake.sent().len(), sent_before);
        assert!(matches!(
            h.dialog(key).await,
            Lookup::Active(ref a) if a.dialog == Dialog::ImportWait
        ));
    }

    #[tokio::test]
    async fn v1_extra_field_warned_v2_unknown_field_rejected_with_path() {
        let h = Harness::new().await;
        start_import(&h).await;
        let v2 = testdata_bytes!("handlers_io/import_v2_unknown_field.json");
        send_file(&h, 2, "v2", "b.json", v2.to_vec()).await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(
            last.text,
            i18n::t(
                Lang::Ru,
                Key::ImportJsonUnknownField,
                &[("path", "birthdays[0].note")]
            )
        );
        let v1 = testdata_bytes!("handlers_io/import_v1_extra_field.json");
        send_file(&h, 3, "v1", "b.json", v1.to_vec()).await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert!(
            last.text.contains(&i18n::t(
                Lang::Ru,
                Key::ImportIgnoredFields,
                &[("fields", "note")]
            )),
            "{}",
            last.text
        );
        assert!(matches!(last.options.markup, Markup::Inline(_)));
    }

    #[tokio::test]
    async fn text_instead_of_file_gets_hint() {
        let h = Harness::new().await;
        start_import(&h).await;
        input(
            &h,
            message(2, private(OWNER), user(OWNER), "Тестовый Персонаж"),
        )
        .await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert_eq!(last.text, text(Key::ImportWaitingFile));
        assert_eq!(h.fake.get_file_calls(), 0);
    }

    #[tokio::test]
    async fn unknown_format_and_empty_file_keep_waiting() {
        let h = Harness::new().await;
        start_import(&h).await;
        send_file(&h, 2, "p", "photo.png", b"\x89PNG....".to_vec()).await;
        assert_eq!(
            h.fake.sent().last().unwrap().text,
            text(Key::ImportBadFormat)
        );
        send_file(&h, 3, "e", "e.csv", b"name,date\n".to_vec()).await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert!(last.text.contains(&text(Key::ImportNothing)));
        assert_eq!(last.options.markup, Markup::None);
        assert!(matches!(
            h.dialog(owner_key()).await,
            Lookup::Active(ref a) if a.dialog == Dialog::ImportWait
        ));
    }

    #[tokio::test]
    async fn preview_lists_at_most_20_reasons() {
        let h = Harness::new().await;
        start_import(&h).await;
        let mut csv = String::from("name,date\nХороший Персонаж,01.01\n");
        for _ in 0..25 {
            csv.push_str("Плохой Персонаж,31.02\n");
        }
        send_file(&h, 2, "f", "f.csv", csv.into_bytes()).await;
        let last = h.fake.sent().last().cloned().unwrap();
        assert!(last.text.contains(&i18n::t(
            Lang::Ru,
            Key::ImportReasonsHeader,
            &[("count", "20")]
        )));
        assert_eq!(last.text.matches("31.02").count(), MAX_REASONS_SHOWN);
    }

    #[tokio::test]
    async fn second_import_within_interval_is_refused() {
        let h = Harness::new().await;
        for round in 0..2u32 {
            start_import(&h).await;
            let base = 10 * round;
            send_file(
                &h,
                base + 2,
                "f",
                "f.csv",
                "name,date\nПерсонаж,01.01\n".as_bytes().to_vec(),
            )
            .await;
            let data = confirm_data(&h);
            press(&h, base + 3, owner_chat(), ChatKind::Private, OWNER, &data).await;
            if round == 1 {
                let alerts = alerts(&h, base + 3);
                assert_eq!(alerts.len(), 1);
                assert!(alerts[0].starts_with(
                    &i18n::t(Lang::Ru, Key::ImportRateLimited, &[("seconds", "")])
                        .chars()
                        .take(10)
                        .collect::<String>()
                ));
            }
        }
        assert_eq!(h.count("birthdays").await, 1);
    }

    #[tokio::test]
    async fn import_logs_no_personal_data() {
        let (capture, _guard) = capture_logs(LogFormat::Text);
        let h = Harness::new().await;
        start_import(&h).await;
        send_file(&h, 2, "f1", "list.csv", CSV_3_OK_2_BAD.as_bytes().to_vec()).await;
        let data = confirm_data(&h);
        press(&h, 3, owner_chat(), ChatKind::Private, OWNER, &data).await;
        press(&h, 4, owner_chat(), ChatKind::Private, OWNER, "v1:exp:csv").await;
        let logs = capture.contents();
        assert!(logs.contains("file_import_done"), "{logs}");
        for secret in ["Персонаж", "31.02", "list.csv", "01.01", "@bad"] {
            assert!(!logs.contains(secret), "{secret} leaked: {logs}");
        }
    }

    // --- export ----------------------------------------------------------

    #[tokio::test]
    async fn export_buttons_send_json_and_csv() {
        let h = Harness::new().await;
        start_import(&h).await;
        send_file(&h, 2, "f1", "list.csv", CSV_3_OK_2_BAD.as_bytes().to_vec()).await;
        let data = confirm_data(&h);
        press(&h, 3, owner_chat(), ChatKind::Private, OWNER, &data).await;
        press(&h, 4, owner_chat(), ChatKind::Private, OWNER, "v1:exp:json").await;
        press(&h, 5, owner_chat(), ChatKind::Private, OWNER, "v1:exp:csv").await;
        let documents = h.fake.documents();
        assert_eq!(documents.len(), 2);
        assert_eq!(documents[0].file_name, files::EXPORT_JSON_FILE_NAME);
        assert_eq!(documents[1].file_name, files::EXPORT_CSV_FILE_NAME);
        assert!(documents[1].bytes.starts_with(files::UTF8_BOM));
        let json = std::str::from_utf8(&documents[0].bytes).unwrap();
        assert!(json.contains("\"format\": \"birthday_bot\""), "{json}");
        assert!(json.contains("Третий Персонаж"));
    }

    #[tokio::test]
    async fn export_of_empty_chat_shows_alert() {
        let h = Harness::new().await;
        press(&h, 2, owner_chat(), ChatKind::Private, OWNER, "v1:exp:json").await;
        assert!(h.fake.documents().is_empty());
        assert_eq!(alerts(&h, 2), [text(Key::ExportEmpty)]);
        assert!(h.chat_row(owner_chat().0).await.is_none(), "no chat row");
    }

    #[tokio::test]
    async fn export_command_offers_both_formats() {
        let h = Harness::new().await;
        run_command(
            &h,
            message(1, private(OWNER), user(OWNER), "/export"),
            |ctx, message| async move { handle_export_command(&ctx, &message).await },
        )
        .await;
        let sent = h.fake.sent_to(owner_chat());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, text(Key::ExportChoose));
        let Markup::Inline(keyboard) = sent[0].options.markup.clone() else {
            panic!("no keyboard");
        };
        let data: Vec<String> = keyboard.buttons().map(|b| b.data().encode()).collect();
        assert_eq!(data, ["v1:exp:json", "v1:exp:csv"]);
    }

    // --- template and aliases ------------------------------------------------

    #[tokio::test]
    async fn template_button_sends_csv_and_hint() {
        let h = Harness::new().await;
        press(&h, 2, owner_chat(), ChatKind::Private, OWNER, "v1:imp:tpl").await;
        let documents = h.fake.documents();
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].file_name, files::TEMPLATE_FILE_NAME);
        assert_eq!(
            h.fake.sent_to(owner_chat()).last().unwrap().text,
            text(Key::ImportTemplateHint)
        );
    }

    #[tokio::test]
    async fn file_alias_sends_template_and_hint_once() {
        let h = Harness::new().await;
        h.ensure_chat(owner_chat().0).await;
        for id in 1..=2 {
            run_command(
                &h,
                message(id, private(OWNER), user(OWNER), "/file"),
                |ctx, message| async move { handle_file_alias(&ctx, &message).await },
            )
            .await;
        }
        assert_eq!(h.fake.documents().len(), 2);
        let hints = h
            .fake
            .sent_to(owner_chat())
            .iter()
            .filter(|m| m.text == text(Key::AliasHint))
            .count();
        assert_eq!(hints, 1);
    }

    #[tokio::test]
    async fn addmany_alias_opens_import_and_hints_once() {
        let h = Harness::new().await;
        for id in 1..=2 {
            run_command(
                &h,
                message(id, private(OWNER), user(OWNER), "/addmany"),
                |ctx, message| async move {
                    let actor = actor_from_message(&message);
                    handle_addmany_alias(&ctx, &message, &actor).await
                },
            )
            .await;
        }
        assert!(matches!(
            h.dialog(owner_key()).await,
            Lookup::Active(ref a) if a.dialog == Dialog::ImportWait
        ));
        let sent = h.fake.sent_to(owner_chat());
        let prompts = sent
            .iter()
            .filter(|m| m.text == i18n::t(Lang::Ru, Key::ImportPrompt, &[("kib", "256")]))
            .count();
        let hints = sent
            .iter()
            .filter(|m| m.text == text(Key::AliasHint))
            .count();
        assert_eq!((prompts, hints), (2, 1));
    }

    #[test]
    fn preview_escapes_values_from_the_file() {
        let preview = Preview {
            format: files::SourceFormat::Csv,
            rows: Vec::new(),
            duplicates: 0,
            rejected: vec![RowReject {
                position: RowPosition::Line(2),
                problem: RowProblem::DateInvalid {
                    shown: "<b>&".into(),
                },
            }],
            ignored_fields: vec!["<i>".into()],
            current: 0,
            limit: 500,
        };
        let html = preview_text(Lang::Ru, &preview).render();
        assert!(html.contains("&lt;b&gt;&amp;"), "{html}");
        assert!(html.contains("&lt;i&gt;"), "{html}");
        assert!(!html.contains("<b>&"));
    }

    #[test]
    fn every_parse_error_and_problem_has_text_in_both_languages() {
        let errors = [
            ParseError::NotUtf8,
            ParseError::JsonSyntax { line: 1, column: 2 },
            ParseError::JsonUnknownField { path: "p".into() },
            ParseError::JsonMissingField { path: "p".into() },
            ParseError::JsonInvalidValue { path: "p".into() },
            ParseError::CsvHeader,
            ParseError::CsvUnknownColumn { column: "c".into() },
            ParseError::CsvDuplicateColumn { column: "c".into() },
            ParseError::CsvSyntax { line: 3 },
            ParseError::TooManyRows { max: 500 },
        ];
        let problems = [
            RowProblem::NameEmpty,
            RowProblem::NameTooLong,
            RowProblem::NameChars,
            RowProblem::DateEmpty,
            RowProblem::DateInvalid { shown: "d".into() },
            RowProblem::YearInvalid { shown: "y".into() },
            RowProblem::UsernameInvalid,
            RowProblem::NoteInvalid,
            RowProblem::Columns,
        ];
        for lang in Lang::ALL {
            for error in &errors {
                let text = parse_error_text(lang, error);
                assert!(!text.is_empty() && !text.contains('{'), "{error:?} {lang}");
            }
            for problem in &problems {
                let text = problem_text(lang, problem);
                assert!(
                    !text.is_empty() && !text.contains('{'),
                    "{problem:?} {lang}"
                );
            }
        }
    }
}
