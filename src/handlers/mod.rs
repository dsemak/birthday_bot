//! Update handlers: the `dptree` tree built by [`schema`] and the [`guard`]
//! wrapper every endpoint runs through.
//!
//! Everything before `check_chat` is pure: plain group chatter costs no
//! storage access, Telegram call or chat quota. Panic payloads and message
//! texts are never logged: they may contain personal data.

pub mod callbacks;
pub mod commands;
pub mod flows;
pub mod maintainer;
pub mod members;
pub mod messages;

use std::convert::Infallible;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures_util::FutureExt;
use teloxide::dispatching::{HandlerExt, UpdateFilterExt, UpdateHandler};
use teloxide::dptree;
use teloxide::types::{
    CallbackQuery, CallbackQueryId, ChatId, ChatMemberUpdated, Me, Message, MessageId, Update,
    UpdateKind, UserId,
};
use tracing::Instrument;

use crate::auth::actor::{actor_from_callback, actor_from_message, callback_chat, chat_kind};
use crate::auth::cache::{authorize_cached, RoleCache};
use crate::auth::{self, Action, Actor, AuthRequest, Decision};
use crate::clock::SharedClock;
use crate::config::{Config, Maintainers, RateLimitConfig};
use crate::dialog::{self, CancelOutcome, DialogKey, DialogTtl};
use crate::error::{AppError, IncidentCode, UserError, UserFacing};
use crate::i18n::{self, Key, Lang};
use crate::ops::backup::BackupHandle;
use crate::ops::health::ProcessMetrics;
use crate::rate_limit::{self, RateLimiter};
use crate::storage::chats::ChatDefaults;
use crate::storage::{ChatRepository, Storage, Transaction};
use crate::telegram::{CallbackData, Html, SendOptions, SharedTelegram};

pub use commands::Command;

/// Error type of the handler tree; uninhabited because [`guard`] turns every
/// error and panic into a reply and a log record.
pub type HandlerError = Infallible;

/// Result of every endpoint of the tree.
type HandlerResult = Result<(), HandlerError>;

/// Seconds shown in the rate-limit notice; the quotas are per minute.
const RATE_LIMIT_NOTICE_SECONDS: &str = "60";

/// Dependencies injected into every handler; cheap to clone.
#[derive(Debug, Clone)]
pub struct Deps<S> {
    /// Telegram API for every reply.
    pub telegram: SharedTelegram,
    /// The database.
    pub db: S,
    /// Source of time.
    pub clock: SharedClock,
    /// Language for updates without a chat row and `language_code`.
    pub default_lang: Lang,
    /// Cache of `getChatMember` results.
    pub roles: Arc<RoleCache>,
    /// Incoming rate limiter.
    pub rate_limit: Arc<RateLimiter>,
    /// Maintainers from the config; `None` means there are none.
    pub maintainers: Option<Arc<Maintainers>>,
    /// Dialog TTL.
    pub dialog_ttl: DialogTtl,
    /// Settings of a lazily created chat row.
    pub chat_defaults: ChatDefaults,
    /// Backup task handle and `/status` counters.
    pub maintainer: maintainer::MaintainerServices,
    /// Record operations with their quotas.
    pub birthdays: crate::services::birthdays::BirthdayService<S>,
    /// File import and export with their quotas.
    pub files: crate::services::files::FileService<S>,
}

impl<S: Storage> Deps<S> {
    /// Bundles the dependencies with default limits and no maintainers.
    pub fn new(telegram: SharedTelegram, db: S, clock: SharedClock, default_lang: Lang) -> Self {
        let roles = Arc::new(RoleCache::new(clock.clone()));
        let rate_limit = Arc::new(RateLimiter::new(&RateLimitConfig::default(), clock.clone()));
        let chat_defaults = ChatDefaults {
            language: default_lang,
            ..ChatDefaults::default()
        };
        let maintainer = maintainer::MaintainerServices::new(
            None,
            Arc::new(ProcessMetrics::new(clock.now_utc())),
        );
        let birthdays = crate::services::birthdays::BirthdayService::new(
            db.clone(),
            crate::domain::limits::Limits::default(),
            chat_defaults,
        );
        let files = crate::services::files::FileService::new(
            db.clone(),
            crate::domain::limits::Limits::default(),
            chat_defaults,
        );
        Self {
            telegram,
            db,
            clock,
            default_lang,
            roles,
            rate_limit,
            maintainers: None,
            dialog_ttl: DialogTtl::default(),
            chat_defaults,
            maintainer,
            birthdays,
            files,
        }
    }

    /// Applies limits, maintainers, dialog TTL and defaults from `config`.
    #[must_use]
    pub fn with_config(self, config: &Config) -> Self {
        let mut deps = self
            .with_rate_limit(&config.rate_limit)
            .with_maintainers(config.maintainers.clone());
        deps.dialog_ttl = DialogTtl::from_limits(&config.limits);
        deps.chat_defaults = ChatDefaults::from_config(&config.defaults);
        deps.default_lang = config.defaults.language;
        deps.birthdays = crate::services::birthdays::BirthdayService::new(
            deps.db.clone(),
            config.limits.to_limits(),
            deps.chat_defaults,
        );
        deps.files = crate::services::files::FileService::new(
            deps.db.clone(),
            config.limits.to_limits(),
            deps.chat_defaults,
        );
        deps
    }

    /// Replaces the rate limiter with a fresh one using `config`.
    #[must_use]
    pub fn with_rate_limit(mut self, config: &RateLimitConfig) -> Self {
        self.rate_limit = Arc::new(RateLimiter::new(config, self.clock.clone()));
        self
    }

    /// Sets the maintainers.
    #[must_use]
    pub fn with_maintainers(mut self, maintainers: Maintainers) -> Self {
        self.maintainers = Some(Arc::new(maintainers));
        self
    }

    /// Sets the backup task handle used by `/backup`.
    #[must_use]
    pub fn with_backup(mut self, handle: BackupHandle) -> Self {
        self.maintainer.backup = Some(handle);
        self
    }

    /// Returns `true` when `actor` is a maintainer.
    pub fn is_maintainer(&self, actor: &Actor) -> bool {
        self.maintainers
            .as_deref()
            .is_some_and(|maintainers| auth::is_maintainer(maintainers, actor))
    }

    /// Interface language for `chat`: the stored chat language, else the
    /// user's `language_code`, else [`Deps::default_lang`]. Never creates a chat
    /// row; a storage failure is logged and treated as "no row".
    async fn lang_for(&self, chat: Option<ChatId>, user_language_code: Option<&str>) -> Lang {
        let stored = match chat {
            Some(chat) => self.stored_lang(chat).await,
            None => None,
        };
        Lang::resolve(stored, user_language_code, self.default_lang)
    }

    async fn stored_lang(&self, chat: ChatId) -> Option<Lang> {
        let lookup = async {
            let mut conn = self.db.session().await?;
            conn.get_chat(chat.0).await
        };
        match lookup.await {
            Ok(row) => row.map(|row| row.language),
            Err(error) => {
                tracing::warn!(
                    event = "lang_lookup_failed",
                    chat_id = chat.0,
                    error_code = error.context(),
                    "chat language lookup failed, using fallback"
                );
                None
            }
        }
    }
}

/// Answer of a callback query, sent exactly once by [`guard`] after the
/// body; the last call wins. Clones share the same state.
#[derive(Debug, Clone, Default)]
pub struct CallbackAnswer {
    state: Arc<Mutex<AnswerText>>,
}

impl CallbackAnswer {
    /// Creates an empty answer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Shows `text` as a short notice.
    pub fn notice(&self, text: impl Into<String>) {
        *self.lock() = AnswerText {
            text: Some(text.into()),
            alert: false,
        };
    }

    /// Shows `text` as a modal alert.
    pub fn alert(&self, text: impl Into<String>) {
        *self.lock() = AnswerText {
            text: Some(text.into()),
            alert: true,
        };
    }

    /// Text and alert flag set so far.
    pub fn get(&self) -> (Option<String>, bool) {
        let state = self.lock();
        (state.text.clone(), state.alert)
    }

    fn lock(&self) -> MutexGuard<'_, AnswerText> {
        // Plain data: poisoning cannot leave it inconsistent, and the guard
        // must still answer after a panic.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Per-update context passed to a handler body by [`guard`].
#[derive(Debug, Clone)]
pub struct Ctx<S> {
    /// The dependencies.
    pub deps: Deps<S>,
    /// Answer of the callback query; `None` for other update kinds.
    pub callback: Option<CallbackAnswer>,
    meta: UpdateMeta,
}

impl<S: Storage> Ctx<S> {
    /// Interface language for this update.
    pub async fn lang(&self) -> Lang {
        self.deps
            .lang_for(self.meta.chat, self.meta.user_language_code.as_deref())
            .await
    }

    /// Localized text of `key` with `args`.
    pub async fn text(&self, key: Key, args: &[(&str, &str)]) -> String {
        i18n::t(self.lang().await, key, args)
    }

    /// Sends the catalog text `key` to the chat (or as the callback notice).
    ///
    /// # Errors
    ///
    /// A failed `sendMessage` is an internal error.
    pub async fn reply(&self, key: Key) -> Result<(), AppError> {
        let text = self.text(key, &[]).await;
        match (&self.meta.reply, &self.callback) {
            (ReplyTarget::Callback(_), Some(answer)) => {
                answer.notice(text);
                Ok(())
            }
            (ReplyTarget::Message { chat, .. }, _) => self
                .deps
                .telegram
                .send_text(*chat, &Html::text(&text), SendOptions::new())
                .await
                .map(|_| ())
                .map_err(|error| AppError::internal("handlers.reply", error)),
            _ => Ok(()),
        }
    }

    /// Shows a refusal: an alert for a callback, otherwise a reply rate-limited
    /// per `(chat, user)` so a flood cannot make the bot spam. Send failures
    /// are logged.
    pub async fn refuse(&self, key: Key, args: &[(&str, &str)]) {
        if let (ReplyTarget::Callback(_), Some(answer)) = (&self.meta.reply, &self.callback) {
            answer.alert(self.text(key, args).await);
            return;
        }
        let ReplyTarget::Message { chat, message } = self.meta.reply else {
            return;
        };
        let user = self.meta.limit_user;
        if !self.deps.rate_limit.try_notice(chat, user) {
            tracing::debug!(event = "refusal_suppressed", chat_id = chat.0);
            return;
        }
        let text = self.text(key, args).await;
        let options = SendOptions::new().reply_to(message);
        if let Err(error) = self
            .deps
            .telegram
            .send_text(chat, &Html::text(&text), options)
            .await
        {
            tracing::warn!(
                event = "refusal_reply_failed",
                error_code = error.code(),
                "refusal reply failed"
            );
        }
    }

    /// Like [`Ctx::refuse_decision`], but a non-member asking to read is
    /// dropped silently: "only administrators" would be false for reading.
    pub async fn refuse_for(&self, action: Action, decision: Decision) {
        if matches!(
            (action, decision),
            (Action::Read, Decision::Deny(auth::DenyReason::NotMember))
        ) {
            tracing::debug!(event = "refusal_silent", reason = "not_member_read");
            return;
        }
        self.refuse_decision(decision).await;
    }

    /// Shows the refusal matching a non-allowing `decision`; reasons that do
    /// not notify the user stay silent.
    pub async fn refuse_decision(&self, decision: Decision) {
        match decision {
            Decision::Allow => {}
            Decision::Deny(reason) if reason.notifies_user() => {
                self.refuse(Key::AccessDenied, &[]).await;
            }
            Decision::Deny(_) => {}
            Decision::RetryLater => self.refuse(Key::PermissionCheckFailed, &[]).await,
        }
    }

    /// Consumes the per-chat quota for an event the bot may act on. Returns
    /// `false` when the event must be dropped (the notice is already handled).
    pub async fn admit_chat(&self) -> bool {
        let Some(chat) = self.meta.chat else {
            return true;
        };
        match self.deps.rate_limit.check_chat(chat, self.meta.limit_user) {
            rate_limit::Decision::Allowed => true,
            rate_limit::Decision::Limited(_) => {
                self.refuse_rate_limited().await;
                false
            }
        }
    }

    /// Checks `request` against the access policy, asking `getChatMember` only
    /// when the role is needed. Denials log only their reason code.
    pub async fn authorize(&self, request: &AuthRequest) -> Decision {
        let decision =
            authorize_cached(&self.deps.roles, self.deps.telegram.as_ref(), request).await;
        match decision {
            Decision::Allow => {}
            Decision::Deny(reason) => tracing::debug!(
                event = "access_denied",
                reason = reason.as_str(),
                action = action_code(request.action),
            ),
            Decision::RetryLater => {
                self.deps.maintainer.metrics.record_auth_retry_later();
                tracing::warn!(
                    event = "access_check_failed",
                    action = action_code(request.action),
                    "rights could not be checked"
                );
            }
        }
        decision
    }

    async fn refuse_rate_limited(&self) {
        self.refuse(Key::RateLimited, &[("seconds", RATE_LIMIT_NOTICE_SECONDS)])
            .await;
    }

    /// Per-user quota for every event with a real sender. A refusal is shown
    /// only when `addressed`; plain group messages are dropped silently.
    async fn admit_user(&self, addressed: bool) -> bool {
        let Some(chat) = self.meta.chat else {
            return true;
        };
        match self.deps.rate_limit.check_user(chat, self.meta.limit_user) {
            rate_limit::Decision::Allowed => true,
            rate_limit::Decision::Limited(_) => {
                if addressed {
                    self.refuse_rate_limited().await;
                }
                false
            }
        }
    }
}

/// Stable code of an action for logs.
const fn action_code(action: Action) -> &'static str {
    match action {
        Action::Read => "read",
        Action::Mutate => "mutate",
        Action::Settings => "settings",
        Action::Import => "import",
        Action::Export => "export",
        Action::Forget => "forget",
        Action::Maintainer => "maintainer",
    }
}

/// Key of the dialog `actor` owns in `chat`; `None` for actors that never
/// get a dialog.
pub fn dialog_key(chat: ChatId, actor: &Actor) -> Option<DialogKey> {
    match actor {
        Actor::User(user) => i64::try_from(user.0)
            .ok()
            .map(|user| DialogKey::user(chat.0, user)),
        Actor::AnonymousAdmin => Some(DialogKey::anonymous_admin(chat.0)),
        Actor::ForeignChannel | Actor::Unknown => None,
    }
}

/// Key of the per-user rate limit: only a real user. Anonymous admins and
/// service accounts would share one global bucket; the chat quota covers them.
const fn limit_user(actor: &Actor) -> Option<UserId> {
    match actor {
        Actor::User(user) => Some(*user),
        Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => None,
    }
}

/// `/cancel` and `v1:cancel`: removes the dialog of `actor` in `chat`.
async fn cancel_dialog<S: Storage>(
    ctx: &Ctx<S>,
    chat: ChatId,
    actor: &Actor,
) -> Result<CancelOutcome, AppError> {
    let Some(key) = dialog_key(chat, actor) else {
        return Ok(CancelOutcome::NothingToCancel);
    };
    let mut tx = ctx.deps.db.begin().await.map_err(AppError::from_storage)?;
    let outcome = dialog::cancel(&mut tx, key, ctx.deps.clock.now_utc())
        .await
        .map_err(AppError::from_dialog)?;
    Transaction::commit(tx)
        .await
        .map_err(AppError::from_storage)?;
    tracing::debug!(
        event = "dialog_cancel",
        outcome = match outcome {
            CancelOutcome::Cancelled => "cancelled",
            CancelOutcome::NothingToCancel => "nothing",
        }
    );
    Ok(outcome)
}

/// Stable name of an update kind for the `update_kind` log field.
pub fn update_kind_name(update: &Update) -> &'static str {
    match &update.kind {
        UpdateKind::Message(_) => "message",
        UpdateKind::EditedMessage(_) => "edited_message",
        UpdateKind::ChannelPost(_) => "channel_post",
        UpdateKind::EditedChannelPost(_) => "edited_channel_post",
        UpdateKind::CallbackQuery(_) => "callback_query",
        UpdateKind::MyChatMember(_) => "my_chat_member",
        UpdateKind::ChatMember(_) => "chat_member",
        _ => "other",
    }
}

/// Runs `body` with panic isolation, error replies and the single callback
/// answer. Channel updates are ignored; the rate limit is not applied here.
pub async fn guard<S: Storage, F, Fut>(update: &Update, deps: &Deps<S>, body: F) -> HandlerResult
where
    F: FnOnce(Ctx<S>) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    let meta = UpdateMeta::of(update);
    let span = meta.span();
    run_guarded(meta, deps, body).instrument(span).await;
    Ok(())
}

/// [`guard`] plus the per-user quota.
async fn guard_limited<S: Storage, F, Fut>(
    update: &Update,
    deps: &Deps<S>,
    addressed: bool,
    body: F,
) -> HandlerResult
where
    F: FnOnce(Ctx<S>) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    guard(update, deps, |ctx| async move {
        if !ctx.admit_user(addressed).await {
            return Ok(());
        }
        body(ctx).await
    })
    .await
}

async fn run_guarded<S: Storage, F, Fut>(meta: UpdateMeta, deps: &Deps<S>, body: F)
where
    F: FnOnce(Ctx<S>) -> Fut,
    Fut: Future<Output = Result<(), AppError>>,
{
    if meta.is_channel {
        tracing::debug!(event = "channel_ignored", update_kind = meta.kind);
        return;
    }
    let callback = matches!(meta.reply, ReplyTarget::Callback(_)).then(CallbackAnswer::new);
    let ctx = Ctx {
        deps: deps.clone(),
        callback: callback.clone(),
        meta: meta.clone(),
    };
    // Build the future inside the async block so a panic while building it
    // is caught too.
    let outcome = AssertUnwindSafe(async move { body(ctx).await })
        .catch_unwind()
        .await;
    let failure = match outcome {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.into_user_facing()),
        Err(_payload) => {
            // The payload is dropped unread: it may contain personal data.
            let code = IncidentCode::generate();
            deps.maintainer.metrics.record_handler_panic();
            tracing::error!(
                event = "handler_panic",
                incident = %code,
                update_kind = meta.kind,
                "handler panicked"
            );
            Some(UserFacing::Incident(code))
        }
    };
    if let Some(failure) = failure {
        report_failure(&meta, deps, callback.as_ref(), failure).await;
    }
    if let (ReplyTarget::Callback(query), Some(answer)) = (&meta.reply, &callback) {
        let (text, alert) = answer.get();
        if let Err(error) = deps
            .telegram
            .answer_callback(query, text.as_deref(), alert)
            .await
        {
            tracing::warn!(
                event = "callback_answer_failed",
                error_code = error.code(),
                "callback answer failed"
            );
        }
    }
}

/// Shows `failure` to the user; member updates get nothing.
async fn report_failure<S: Storage>(
    meta: &UpdateMeta,
    deps: &Deps<S>,
    callback: Option<&CallbackAnswer>,
    failure: UserFacing,
) {
    let lang = deps
        .lang_for(meta.chat, meta.user_language_code.as_deref())
        .await;
    let Some(text) = failure_text(lang, failure) else {
        return;
    };
    match (&meta.reply, callback) {
        (ReplyTarget::Callback(_), Some(answer)) => answer.alert(text),
        (ReplyTarget::Message { chat, message }, _) => {
            let options = SendOptions::new().reply_to(*message);
            if let Err(error) = deps
                .telegram
                .send_text(*chat, &Html::text(&text), options)
                .await
            {
                tracing::warn!(
                    event = "error_reply_failed",
                    error_code = error.code(),
                    "error reply failed"
                );
            }
        }
        _ => {}
    }
}

/// Localized text for a failure; `None` when nothing should be shown.
fn failure_text(lang: Lang, failure: UserFacing) -> Option<String> {
    match failure {
        UserFacing::Incident(code) => Some(incident_text(lang, code)),
        UserFacing::Error(error) => match user_error_text(lang, error) {
            Some(text) => Some(text),
            None => {
                // No catalog entry: treat as an incident so the user still
                // gets a neutral reply.
                let code = IncidentCode::generate();
                tracing::warn!(
                    event = "user_error_without_text",
                    incident = %code,
                    error_code = error.code(),
                    "user error has no localized text"
                );
                Some(incident_text(lang, code))
            }
        },
    }
}

/// Neutral text of an internal error with only its incident code.
fn incident_text(lang: Lang, code: IncidentCode) -> String {
    let code = code.to_string();
    i18n::t(lang, Key::InternalError, &[("incident_id", &code)])
}

/// Localized text of a user error; `None` makes [`guard`] show the incident
/// text.
pub fn user_error_text(lang: Lang, error: UserError) -> Option<String> {
    let text = match error {
        UserError::StaleButton => i18n::t(lang, Key::ButtonExpired, &[]),
        UserError::DialogExpired => i18n::t(lang, Key::DialogExpired, &[]),
        UserError::NotFound => i18n::t(lang, Key::RecordNotFound, &[]),
        UserError::InvalidInput(_) | UserError::LimitReached { .. } => {
            return flows::add::user_error_text(lang, error);
        }
        UserError::FileTooLarge { max_bytes } => i18n::t(
            lang,
            Key::ImportFileTooLarge,
            &[("kib", &flows::io::limit_kib(max_bytes).to_string())],
        ),
    };
    Some(text)
}

/// Builds the handler tree. Branch order matters: foreign-channel and
/// migration messages first, then commands, then [`messages::handle`].
pub fn schema<S: Storage>() -> UpdateHandler<HandlerError> {
    let messages = Update::filter_message()
        .branch(
            dptree::filter(|message: Message| is_foreign_sender(&message))
                .endpoint(on_ignored::<S>),
        )
        .branch(
            dptree::filter(|message: Message| is_migration(&message)).endpoint(on_migration::<S>),
        )
        .branch(
            dptree::entry()
                .filter_command::<Command>()
                .endpoint(on_command::<S>),
        )
        .branch(dptree::endpoint(on_message::<S>));
    dptree::entry()
        .branch(messages)
        .branch(Update::filter_callback_query().endpoint(on_callback::<S>))
        .branch(Update::filter_my_chat_member().endpoint(on_bot_status::<S>))
        .branch(Update::filter_chat_member().endpoint(on_user_status::<S>))
}

/// `sender_chat` is another chat: a channel post or an automatic forward.
fn is_foreign_sender(message: &Message) -> bool {
    matches!(actor_from_message(message), Actor::ForeignChannel)
}

/// Service message of a group → supergroup migration.
fn is_migration(message: &Message) -> bool {
    message.migrate_to_chat_id().is_some() || message.migrate_from_chat_id().is_some()
}

async fn on_ignored<S: Storage>(update: Update, deps: Deps<S>) -> HandlerResult {
    guard_limited(&update, &deps, false, |_ctx| async move {
        tracing::debug!(event = "foreign_sender_ignored");
        Ok(())
    })
    .await
}

/// Telegram service updates skip every quota: Telegram bounds their rate,
/// and dropping one would leave a chat removed, unmigrated or with a stale
/// cached role.
async fn on_migration<S: Storage>(
    update: Update,
    deps: Deps<S>,
    message: Message,
) -> HandlerResult {
    guard(&update, &deps, |ctx| async move {
        members::migrate(&ctx.deps, &message).await.map(|_| ())
    })
    .await
}

async fn on_command<S: Storage>(
    update: Update,
    deps: Deps<S>,
    message: Message,
    command: Command,
) -> HandlerResult {
    // A maintainer command in a group is treated as unaddressed so it does
    // not reveal itself.
    let addressed = !command.is_silent_in(chat_kind(&message.chat));
    guard_limited(&update, &deps, addressed, |ctx| async move {
        commands::handle(&ctx, &message, command).await
    })
    .await
}

async fn on_message<S: Storage>(
    update: Update,
    deps: Deps<S>,
    me: Me,
    message: Message,
) -> HandlerResult {
    let addressed = messages::is_addressed(&message, &me);
    guard_limited(&update, &deps, addressed, |ctx| async move {
        messages::handle(&ctx, &message, &me).await
    })
    .await
}

async fn on_callback<S: Storage>(
    update: Update,
    deps: Deps<S>,
    query: CallbackQuery,
) -> HandlerResult {
    guard_limited(&update, &deps, true, |ctx| async move {
        handle_callback(&ctx, &query).await
    })
    .await
}

/// Callback branch: chat quota, decoding, then the route. `v1:cancel` needs
/// no role; every other button is authorized first.
async fn handle_callback<S: Storage>(ctx: &Ctx<S>, query: &CallbackQuery) -> Result<(), AppError> {
    if !ctx.admit_chat().await {
        return Ok(());
    }
    let data = match query.data.as_deref().map(CallbackData::decode) {
        Some(Ok(data)) => data,
        Some(Err(_)) | None => {
            tracing::debug!(event = "callback_stale", error_code = "callback_stale");
            return Err(AppError::User(UserError::StaleButton));
        }
    };
    let Some((chat, kind)) = callback_chat(query) else {
        tracing::debug!(
            event = "callback_stale",
            error_code = "callback_without_message"
        );
        return Err(AppError::User(UserError::StaleButton));
    };
    match data {
        CallbackData::Cancel => {
            // Touches only the presser's own dialog, so no role is needed.
            let actor = actor_from_callback(query);
            let key = match cancel_dialog(ctx, chat, &actor).await? {
                CancelOutcome::Cancelled => Key::DialogCancelled,
                CancelOutcome::NothingToCancel => Key::NothingToCancel,
            };
            ctx.reply(key).await
        }
        other => {
            // Rights come before the record, nonce or route: a member must
            // not learn anything from a button, not even whether it is stale.
            let actor = actor_from_callback(query);
            let request = AuthRequest {
                chat_id: chat,
                kind,
                actor,
                action: callback_action(&other),
                is_maintainer: ctx.deps.is_maintainer(&actor),
            };
            let decision = ctx.authorize(&request).await;
            if !decision.is_allowed() {
                ctx.refuse_for(request.action, decision).await;
                return Ok(());
            }
            callbacks::route(ctx, &callbacks::Press::new(query, chat, kind), other).await
        }
    }
}

/// Action a button needs. `v1:menu` needs an admin action although `/menu`
/// is a read, because the menu leads to admin screens. Dialog steps need
/// the action that started the dialog.
const fn callback_action(data: &CallbackData) -> Action {
    match data {
        CallbackData::Upcoming | CallbackData::Me | CallbackData::Cancel => Action::Read,
        CallbackData::Menu
        | CallbackData::List { .. }
        | CallbackData::Card { .. }
        | CallbackData::ImportExport
        | CallbackData::Export(_) => Action::Export,
        CallbackData::Edit { .. }
        | CallbackData::Clear { .. }
        | CallbackData::Delete { .. }
        | CallbackData::DeleteConfirm { .. }
        | CallbackData::Add
        | CallbackData::AddSkip
        | CallbackData::AddSave
        | CallbackData::AddDuplicate => Action::Mutate,
        CallbackData::Settings
        | CallbackData::NotificationsOn
        | CallbackData::NotificationsOff
        | CallbackData::Timezone(_)
        | CallbackData::TimezoneOther
        | CallbackData::NotifyTime(_)
        | CallbackData::Advance(_)
        | CallbackData::Feb29(_)
        | CallbackData::Template
        | CallbackData::TemplateReset
        | CallbackData::Language(_) => Action::Settings,
        CallbackData::Import
        | CallbackData::ImportTemplate
        | CallbackData::ImportConfirm { .. } => Action::Import,
        CallbackData::Forget | CallbackData::ForgetConfirm { .. } => Action::Forget,
    }
}

/// No quota, see [`on_migration`].
async fn on_bot_status<S: Storage>(
    update: Update,
    deps: Deps<S>,
    member: ChatMemberUpdated,
) -> HandlerResult {
    guard(&update, &deps, |ctx| async move {
        members::bot_status_changed(&ctx.deps, &member).await
    })
    .await
}

/// No quota, see [`on_migration`].
async fn on_user_status<S: Storage>(
    update: Update,
    deps: Deps<S>,
    member: ChatMemberUpdated,
) -> HandlerResult {
    guard(&update, &deps, |ctx| async move {
        members::user_status_changed(&ctx.deps, &member);
        Ok(())
    })
    .await
}

/// State behind [`CallbackAnswer`].
#[derive(Debug, Default)]
struct AnswerText {
    text: Option<String>,
    alert: bool,
}

/// Fields of an update that are safe to log and needed for replies.
#[derive(Debug, Clone)]
struct UpdateMeta {
    update_id: u32,
    kind: &'static str,
    chat: Option<ChatId>,
    user_id: Option<u64>,
    /// Key of the per-user quota and of the refusal notice.
    limit_user: Option<UserId>,
    user_language_code: Option<String>,
    is_channel: bool,
    reply: ReplyTarget,
}

/// Where an error notice for the update goes.
#[derive(Debug, Clone)]
enum ReplyTarget {
    /// Reply to a message in its chat.
    Message { chat: ChatId, message: MessageId },
    /// Answer the callback query.
    Callback(CallbackQueryId),
    /// Nothing to reply to.
    None,
}

impl UpdateMeta {
    fn of(update: &Update) -> Self {
        let chat = update.chat();
        let user = update.from();
        let (reply, actor) = match &update.kind {
            UpdateKind::Message(message) => (
                ReplyTarget::Message {
                    chat: message.chat.id,
                    message: message.id,
                },
                actor_from_message(message),
            ),
            UpdateKind::CallbackQuery(query) => (
                ReplyTarget::Callback(query.id.clone()),
                actor_from_callback(query),
            ),
            _ => (
                ReplyTarget::None,
                match user {
                    Some(user) if !user.is_bot => Actor::User(user.id),
                    _ => Actor::Unknown,
                },
            ),
        };
        Self {
            update_id: update.id.0,
            kind: update_kind_name(update),
            chat: chat.map(|chat| chat.id),
            user_id: user.map(|user| user.id.0),
            limit_user: limit_user(&actor),
            user_language_code: user.and_then(|user| user.language_code.clone()),
            is_channel: chat.is_some_and(|chat| chat.is_channel()),
            reply,
        }
    }

    fn span(&self) -> tracing::Span {
        // Only ids and the kind: teloxide `{:?}` may contain personal data.
        tracing::info_span!(
            "update",
            update_id = self.update_id,
            chat_id = self.chat.map(|chat| chat.0),
            user_id = self.user_id,
            update_kind = self.kind,
        )
    }
}

/// Shared fixtures of the handler tests.
#[cfg(test)]
mod testkit {
    use std::sync::Arc;

    use chrono::{DateTime, TimeZone, Utc};
    use teloxide::types::{ChatId, Me, Update, UserId};
    use tracing::subscriber::DefaultGuard;
    use tracing::Level;

    use super::{schema, Deps};
    use crate::clock::FakeClock;
    use crate::config::Maintainers;
    use crate::dialog::{self, ActiveDialog, Dialog, DialogKey, DialogTtl, Lookup};
    use crate::i18n::{self, Key, Lang};
    use crate::logging::{LogCapture, LogFormat};
    use crate::storage::chats::{Chat, ChatDefaults, ChatKind};
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::{ChatRepository, Storage, Transaction as _};
    use crate::telegram::{FakeTelegram, MemberStatus, SharedTelegram};

    pub const BOT_USERNAME: &str = "test_bot";
    const BOT_ID: u64 = 1;
    /// Synthetic first name; must never appear in logs.
    pub const USER_NAME: &str = "Qwzxv";
    /// Synthetic text with a date; must never appear in logs.
    pub const SECRET_TEXT: &str = "Zyxwvut Qponml 31.12";

    /// Fixed start time of the fake clock.
    pub fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
    }

    pub fn fixture(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    /// The bot itself.
    pub fn me() -> Me {
        let mut me = fixture(testdata!("handlers/me.json"));
        me["id"] = BOT_ID.into();
        me["username"] = BOT_USERNAME.into();
        serde_json::from_value(me).unwrap()
    }

    pub fn private(id: u64) -> serde_json::Value {
        let mut chat = fixture(testdata!("handlers/private_chat.json"));
        chat["id"] = id.into();
        chat["first_name"] = USER_NAME.into();
        chat
    }

    pub fn group(id: i64) -> serde_json::Value {
        let mut chat = fixture(testdata!("handlers/supergroup_chat.json"));
        chat["id"] = id.into();
        chat
    }

    pub fn channel(id: i64) -> serde_json::Value {
        let mut chat = fixture(testdata!("handlers/channel_chat.json"));
        chat["id"] = id.into();
        chat
    }

    /// A user with `language_code = "ru"`.
    pub fn user(id: u64) -> serde_json::Value {
        user_lang(id, "ru")
    }

    pub fn user_lang(id: u64, lang: &str) -> serde_json::Value {
        let mut user = fixture(testdata!("handlers/user.json"));
        user["id"] = id.into();
        user["first_name"] = USER_NAME.into();
        user["language_code"] = lang.into();
        user
    }

    pub fn bot_user() -> serde_json::Value {
        let mut bot = fixture(testdata!("handlers/bot_user.json"));
        bot["id"] = BOT_ID.into();
        bot["username"] = BOT_USERNAME.into();
        bot
    }

    /// Parses an update as the dispatcher does: teloxide's `UpdateKind` cannot
    /// be deserialized from a `serde_json::Value`.
    pub fn parse_update(value: serde_json::Value) -> Update {
        serde_json::from_str(&value.to_string()).unwrap()
    }

    /// Message JSON with id `100 + update_id`.
    pub fn message_json(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
    ) -> serde_json::Value {
        let mut message = fixture(testdata!("handlers/message.json"));
        message["message_id"] = (100 + update_id).into();
        message["chat"] = chat;
        message["from"] = from;
        message
    }

    pub fn wrap(update_id: u32, message: serde_json::Value) -> Update {
        let mut update = fixture(testdata!("handlers/message_update.json"));
        update["update_id"] = update_id.into();
        update["message"] = message;
        parse_update(update)
    }

    pub fn message(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
        text: &str,
    ) -> Update {
        let mut json = message_json(update_id, chat, from);
        json["text"] = text.into();
        wrap(update_id, json)
    }

    pub fn reply(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
        text: &str,
        reply_to: i32,
        author: serde_json::Value,
    ) -> Update {
        let mut json = message_json(update_id, chat.clone(), from);
        json["text"] = text.into();
        json["reply_to_message"] = prompt_json(reply_to, chat, author);
        wrap(update_id, json)
    }

    /// Prompt message `message_id` by `author`, as the `reply_to_message` of an
    /// answer.
    pub fn prompt_json(
        message_id: i32,
        chat: serde_json::Value,
        author: serde_json::Value,
    ) -> serde_json::Value {
        let mut prompt = fixture(testdata!("handlers/message.json"));
        prompt["message_id"] = message_id.into();
        prompt["chat"] = chat;
        prompt["from"] = author;
        prompt["text"] = "prompt".into();
        prompt
    }

    pub fn document_json(
        file_id: &str,
        file_unique_id: &str,
        file_name: &str,
        size: usize,
    ) -> serde_json::Value {
        let mut document = fixture(testdata!("handlers/document.json"));
        document["file_id"] = file_id.into();
        document["file_unique_id"] = file_unique_id.into();
        document["file_name"] = file_name.into();
        document["file_size"] = size.into();
        document
    }

    /// The `GroupAnonymousBot` account of anonymous admin messages.
    pub fn anonymous_admin() -> serde_json::Value {
        fixture(testdata!("handlers/group_anonymous_bot.json"))
    }

    pub fn anonymous_admin_message(update_id: u32, group_id: i64, text: &str) -> Update {
        let mut json = message_json(update_id, group(group_id), anonymous_admin());
        json["sender_chat"] = group(group_id);
        json["text"] = text.into();
        wrap(update_id, json)
    }

    pub fn foreign_channel_message(
        update_id: u32,
        group_id: i64,
        channel_id: i64,
        text: &str,
    ) -> Update {
        let from = fixture(testdata!("handlers/channel_bot.json"));
        let mut json = message_json(update_id, group(group_id), from);
        json["sender_chat"] = channel(channel_id);
        json["text"] = text.into();
        wrap(update_id, json)
    }

    pub fn callback(update_id: u32, chat: serde_json::Value, from_id: u64, data: &str) -> Update {
        callback_from(update_id, chat, user(from_id), data)
    }

    pub fn callback_from(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
        data: &str,
    ) -> Update {
        let mut update = fixture(testdata!("handlers/callback_query_update.json"));
        update["update_id"] = update_id.into();
        let query = &mut update["callback_query"];
        query["id"] = format!("cbq{update_id}").into();
        query["from"] = from;
        query["data"] = data.into();
        query["message"]["chat"] = chat;
        query["message"]["from"] = bot_user();
        parse_update(update)
    }

    /// Captures logs of the calling thread at TRACE in `format`.
    pub fn capture_logs(format: LogFormat) -> (LogCapture, DefaultGuard) {
        let capture = LogCapture::new();
        let guard = capture.set_default(format, Level::TRACE);
        (capture, guard)
    }

    /// Fake Telegram, fake clock and migrated in-memory DB.
    pub struct Harness {
        pub fake: Arc<FakeTelegram>,
        pub clock: FakeClock,
        pub deps: Deps<SqliteStorage>,
    }

    impl Harness {
        pub async fn new() -> Self {
            let fake = FakeTelegram::shared();
            let clock = FakeClock::new(now());
            let db = SqliteStorage::open_in_memory().await.unwrap();
            db.migrate().await.unwrap();
            let telegram: SharedTelegram = fake.clone();
            let deps = Deps::new(telegram, db, clock.shared(), Lang::Ru);
            Self { fake, clock, deps }
        }

        pub async fn with_maintainers(ids: &[u64]) -> Self {
            let mut harness = Self::new().await;
            let maintainers = serde_json::to_value(ids).unwrap();
            let maintainers: Maintainers = serde_json::from_value(maintainers).unwrap();
            harness.deps = harness.deps.with_maintainers(maintainers);
            harness
        }

        /// Caches the role of `user` in `chat` via a `getChatMember` answered
        /// with `status`.
        pub async fn cache_role(&self, chat: ChatId, user: UserId, status: MemberStatus) {
            self.fake.set_member_status(chat, user, status);
            self.deps.roles.lookup(self.fake.as_ref(), chat, user).await;
        }

        /// Runs `update` through [`schema`] and checks that it was handled.
        pub async fn run(&self, update: Update) {
            let result = schema::<SqliteStorage>()
                .dispatch(teloxide::dptree::deps![update, self.deps.clone(), me()])
                .await;
            assert!(
                matches!(result, std::ops::ControlFlow::Break(Ok(()))),
                "update was not handled"
            );
        }

        pub fn text(&self, lang: Lang, key: Key) -> String {
            i18n::t(lang, key, &[])
        }

        pub async fn ensure_chat(&self, chat: i64) {
            let kind = if chat > 0 {
                ChatKind::Private
            } else {
                ChatKind::Supergroup
            };
            let mut tx = self.deps.db.begin().await.unwrap();
            tx.ensure_chat(chat, kind, Some("ru"), &ChatDefaults::default(), now())
                .await
                .unwrap();
            tx.commit().await.unwrap();
        }

        pub async fn chat_row(&self, chat: i64) -> Option<Chat> {
            let mut conn = self.deps.db.session().await.unwrap();
            conn.get_chat(chat).await.unwrap()
        }

        /// Starts a dialog in storage; the chat row must exist.
        pub async fn start_dialog(&self, key: DialogKey, dialog: Dialog) -> ActiveDialog {
            let mut tx = self.deps.db.begin().await.unwrap();
            let active = dialog::start(&mut tx, key, dialog, DialogTtl::default(), self.now())
                .await
                .unwrap();
            tx.commit().await.unwrap();
            active
        }

        /// Dialog of `key` at the fake clock's time.
        pub async fn dialog(&self, key: DialogKey) -> Lookup {
            let mut conn = self.deps.db.session().await.unwrap();
            dialog::load(&mut conn, key, self.now()).await.unwrap()
        }

        pub fn now(&self) -> DateTime<Utc> {
            use crate::clock::Clock;
            self.clock.now_utc()
        }

        pub async fn count(&self, table: &str) -> i64 {
            let mut conn = self.deps.db.pool().acquire().await.unwrap();
            sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&mut *conn)
                .await
                .unwrap()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use teloxide::types::Me;
    use teloxide::utils::command::BotCommands;

    use super::testkit::{self as kit, capture_logs, Harness};
    use super::*;
    use crate::clock::FakeClock;
    use crate::dialog::Dialog;
    use crate::logging::LogFormat;
    use crate::storage::chats::{ChatDefaults, ChatKind};
    use crate::storage::sqlite::SqliteStorage;
    use crate::telegram::fake::Method;
    use crate::telegram::{ApiError, FakeTelegram, MemberStatus};

    // Synthetic fixture values; they must never appear in logs.
    const USER_NAME: &str = "Qwzxv";
    const SECRET_TEXT: &str = "Zyxwvut Qponml 31.12";

    fn me() -> Me {
        serde_json::from_value(kit::fixture(testdata!("handlers/me.json"))).unwrap()
    }

    fn private_chat(id: i64) -> serde_json::Value {
        let mut chat = kit::fixture(testdata!("handlers/private_chat.json"));
        chat["id"] = id.into();
        chat["first_name"] = USER_NAME.into();
        chat
    }

    fn group_chat(id: i64) -> serde_json::Value {
        let mut chat = kit::fixture(testdata!("handlers/supergroup_chat.json"));
        chat["id"] = id.into();
        chat
    }

    fn channel_chat(id: i64) -> serde_json::Value {
        let mut chat = kit::fixture(testdata!("handlers/channel_chat.json"));
        chat["id"] = id.into();
        chat
    }

    fn user(id: u64, lang: &str) -> serde_json::Value {
        let mut user = kit::fixture(testdata!("handlers/user.json"));
        user["id"] = id.into();
        user["first_name"] = USER_NAME.into();
        user["language_code"] = lang.into();
        user
    }

    fn parse_update(value: serde_json::Value) -> Update {
        serde_json::from_str(&value.to_string()).unwrap()
    }

    fn message_update(
        update_id: u32,
        chat: serde_json::Value,
        from: serde_json::Value,
        text: &str,
    ) -> Update {
        let mut update = kit::fixture(testdata!("handlers/message_update.json"));
        update["update_id"] = update_id.into();
        let message = &mut update["message"];
        message["message_id"] = (100 + update_id).into();
        message["chat"] = chat;
        message["from"] = from;
        message["text"] = text.into();
        parse_update(update)
    }

    fn callback_update(update_id: u32, chat: serde_json::Value, data: &str) -> Update {
        let mut update = kit::fixture(testdata!(
            "handlers/callback_query_update_without_author.json"
        ));
        update["update_id"] = update_id.into();
        let query = &mut update["callback_query"];
        query["id"] = format!("cbq{update_id}").into();
        query["from"] = user(7, "ru");
        query["data"] = data.into();
        query["message"]["chat"] = chat;
        parse_update(update)
    }

    fn my_chat_member_update(update_id: u32, chat: serde_json::Value) -> Update {
        let mut update = kit::fixture(testdata!("handlers/my_chat_member_update.json"));
        update["update_id"] = update_id.into();
        let member = &mut update["my_chat_member"];
        member["chat"] = chat;
        member["from"] = user(7, "ru");
        parse_update(update)
    }

    async fn deps_with(fake: &Arc<FakeTelegram>) -> Deps<SqliteStorage> {
        let db = SqliteStorage::open_in_memory().await.unwrap();
        db.migrate().await.unwrap();
        let telegram: SharedTelegram = fake.clone();
        let clock: SharedClock = Arc::new(FakeClock::new(chrono::Utc::now()));
        fake.set_default_member_status(MemberStatus::Member);
        Deps::new(telegram, db, clock, Lang::Ru)
    }

    async fn run(deps: &Deps<SqliteStorage>, update: Update) {
        let handler = schema::<SqliteStorage>();
        let result = handler
            .dispatch(dptree::deps![update, deps.clone(), me()])
            .await;
        assert!(
            matches!(result, std::ops::ControlFlow::Break(Ok(()))),
            "update was not handled"
        );
    }

    fn text_of(lang: Lang, key: Key) -> String {
        i18n::t(lang, key, &[])
    }

    #[tokio::test]
    async fn start_shows_menu_and_help_is_contextual() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        run(
            &deps,
            message_update(1, private_chat(42), user(42, "ru"), "/start"),
        )
        .await;
        run(
            &deps,
            message_update(2, private_chat(42), user(42, "ru"), "/help"),
        )
        .await;
        let sent = fake.sent_to(ChatId(42));
        assert_eq!(sent.len(), 2);
        assert!(sent[0]
            .text
            .starts_with(&text_of(Lang::Ru, Key::StartGreeting)));
        assert!(
            matches!(
                sent[0].options.markup,
                crate::telegram::api::Markup::Inline(_)
            ),
            "the main menu"
        );
        assert_eq!(
            sent[1].text,
            flows::help::help_text(Lang::Ru, flows::help::Persona::PrivateOwner).plain_text()
        );
    }

    #[tokio::test]
    async fn start_uses_user_language_without_chat_row() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        run(
            &deps,
            message_update(1, private_chat(42), user(42, "en-US"), "/start"),
        )
        .await;
        assert!(fake.sent_to(ChatId(42))[0]
            .text
            .starts_with(&text_of(Lang::En, Key::StartGreeting)));
    }

    #[tokio::test]
    async fn stored_chat_language_wins_and_reading_creates_no_row() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        // A chat without a row: answering /help must not create one.
        run(
            &deps,
            message_update(1, group_chat(-100), user(7, "en"), "/help"),
        )
        .await;
        {
            let mut conn = deps.db.session().await.unwrap();
            assert!(conn.get_chat(-100).await.unwrap().is_none());
        }
        // A chat with a stored language: the member's language is ignored.
        let defaults = ChatDefaults::default();
        let mut tx = deps.db.begin().await.unwrap();
        tx.ensure_chat(
            -200,
            ChatKind::Supergroup,
            Some("ru"),
            &defaults,
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        run(
            &deps,
            message_update(2, group_chat(-200), user(7, "en"), "/help"),
        )
        .await;
        assert_eq!(
            fake.sent_to(ChatId(-200))[0].text,
            flows::help::help_text(Lang::Ru, flows::help::Persona::GroupMember).plain_text()
        );
    }

    #[tokio::test]
    async fn command_for_another_bot_is_ignored_in_group() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        run(
            &deps,
            message_update(1, group_chat(-100), user(7, "ru"), "/start@other_bot"),
        )
        .await;
        run(
            &deps,
            message_update(2, group_chat(-100), user(7, "ru"), SECRET_TEXT),
        )
        .await;
        assert!(fake.sent().is_empty());
        run(
            &deps,
            message_update(3, group_chat(-100), user(7, "ru"), "/start@test_bot"),
        )
        .await;
        assert_eq!(fake.sent_to(ChatId(-100)).len(), 1);
    }

    #[tokio::test]
    async fn private_text_gets_help_hint() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        run(
            &deps,
            message_update(1, private_chat(42), user(42, "ru"), SECRET_TEXT),
        )
        .await;
        assert_eq!(
            fake.sent_to(ChatId(42))[0].text,
            text_of(Lang::Ru, Key::UnknownInputPrivate)
        );
    }

    #[tokio::test]
    async fn channel_updates_are_ignored_before_handlers() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(&deps, my_chat_member_update(1, channel_chat(-1001))).await;
        run(&deps, callback_update(2, channel_chat(-1001), "v1:x")).await;
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
        let logs = capture.contents();
        assert!(logs.contains("channel_ignored"), "{logs}");
        assert!(!logs.contains("chat_bot_added"), "{logs}");
    }

    #[tokio::test]
    async fn member_updates_are_accepted_without_replies() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        run(&deps, my_chat_member_update(1, group_chat(-100))).await;
        // No reply and no role lookup; the only call is the onboarding.
        let sent = fake.sent();
        assert_eq!(fake.calls().len(), 1, "{:?}", fake.calls());
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].options.reply_to, None);
    }

    #[tokio::test]
    async fn stale_callback_is_answered_once_with_alert() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        // `v1:me` has no registered flow, so it is stale for an admin.
        fake.set_default_member_status(MemberStatus::Administrator);
        for (id, data) in [(1, "garbage"), (2, "v1:me")] {
            let update = callback_update(id, group_chat(-100), data);
            run(&deps, update).await;
            let query = CallbackQueryId(format!("cbq{id}"));
            let answers = fake.callback_answers_for(&query);
            assert_eq!(answers.len(), 1, "{data}");
            assert!(answers[0].alert);
            assert_eq!(
                answers[0].text.as_deref(),
                Some(text_of(Lang::Ru, Key::ButtonExpired).as_str())
            );
        }
        assert!(fake.sent().is_empty());
    }

    #[tokio::test]
    async fn callback_answered_once_after_success_with_handler_text() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let update = callback_update(1, group_chat(-100), "v1:menu");
        guard(&update, &deps, |ctx| async move {
            let answer = ctx.callback.unwrap();
            answer.notice("first");
            answer.notice("second");
            Ok(())
        })
        .await
        .unwrap();
        let answers = fake.callback_answers();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].text.as_deref(), Some("second"));
        assert!(!answers[0].alert);
    }

    #[tokio::test]
    async fn callback_answer_failure_is_logged_not_propagated() {
        let fake = FakeTelegram::shared();
        fake.fail_always(
            Method::AnswerCallback,
            None,
            ApiError::permanent("invalid_query_id"),
        );
        let deps = deps_with(&fake).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        let update = callback_update(1, group_chat(-100), "v1:menu");
        assert!(guard(&update, &deps, |_ctx| async { Ok(()) }).await.is_ok());
        assert_eq!(fake.call_count(Method::AnswerCallback), 1);
        assert!(capture.contents().contains("callback_answer_failed"));
    }

    #[tokio::test]
    async fn panic_in_callback_is_answered_once_with_incident() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let update = callback_update(1, group_chat(-100), "v1:menu");
        guard(&update, &deps, |ctx| async move {
            ctx.callback.unwrap().notice("lost");
            panic!("forced panic {SECRET_TEXT}");
        })
        .await
        .unwrap();
        let answers = fake.callback_answers();
        assert_eq!(answers.len(), 1);
        assert!(answers[0].alert);
        let text = answers[0].text.clone().unwrap();
        let prefix = text_of(Lang::Ru, Key::InternalError).replace("{incident_id}", "");
        assert!(text.starts_with(&prefix), "{text}");
        assert!(!text.contains(SECRET_TEXT));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn panic_is_logged_with_incident_and_next_update_is_served() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let (capture, _guard) = capture_logs(LogFormat::Json);
        let first = message_update(1, private_chat(42), user(42, "ru"), SECRET_TEXT);
        guard(&first, &deps, |_ctx| async move {
            panic!("forced panic {SECRET_TEXT}");
        })
        .await
        .unwrap();
        let second = message_update(2, private_chat(42), user(42, "ru"), SECRET_TEXT);
        guard(
            &second,
            &deps,
            |_ctx| -> std::future::Ready<Result<(), AppError>> {
                panic!("sync panic {SECRET_TEXT}")
            },
        )
        .await
        .unwrap();
        run(
            &deps,
            message_update(3, private_chat(42), user(42, "ru"), "/start"),
        )
        .await;

        let sent = fake.sent_to(ChatId(42));
        assert_eq!(sent.len(), 3);
        let logs = capture.contents();
        assert_eq!(logs.matches("handler_panic").count(), 2, "{logs}");
        // Caught panics feed the `handler_panics` counter of /status.
        assert_eq!(deps.maintainer.metrics.counters(0).handler_panics, 2);
        let panics = logs.lines().filter(|l| l.contains("handler_panic"));
        for ((msg, line), replied) in sent.iter().zip(panics).zip([101, 102]) {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let code = v["incident"].as_str().unwrap();
            assert_eq!(code.len(), 8);
            assert!(msg.text.contains(code), "{}", msg.text);
            assert_eq!(msg.options.reply_to, Some(MessageId(replied)));
        }
        assert!(sent[2]
            .text
            .starts_with(&text_of(Lang::Ru, Key::StartGreeting)));
        assert!(!logs.contains(SECRET_TEXT), "{logs}");
        assert!(!logs.contains(USER_NAME), "{logs}");
    }

    #[tokio::test]
    async fn internal_error_shows_only_incident_code() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let update = message_update(1, private_chat(42), user(42, "en"), SECRET_TEXT);
        guard(&update, &deps, |_ctx| async {
            Err(AppError::internal(
                "test.failure",
                std::io::Error::other(SECRET_TEXT),
            ))
        })
        .await
        .unwrap();
        let sent = fake.sent_to(ChatId(42));
        assert_eq!(sent.len(), 1);
        let prefix = text_of(Lang::En, Key::InternalError).replace("{incident_id}", "");
        assert!(sent[0].text.starts_with(&prefix), "{}", sent[0].text);
        assert!(!sent[0].text.contains(SECRET_TEXT));
    }

    #[tokio::test]
    async fn user_error_is_localized() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let update = message_update(1, group_chat(-100), user(7, "ru"), "/x");
        guard(&update, &deps, |_ctx| async {
            Err(AppError::User(UserError::NotFound))
        })
        .await
        .unwrap();
        assert_eq!(
            fake.sent_to(ChatId(-100))[0].text,
            text_of(Lang::Ru, Key::RecordNotFound)
        );
    }

    #[test]
    fn every_user_error_gets_a_reply_text() {
        let errors = [
            UserError::NotFound,
            UserError::LimitReached { limit: 5 },
            UserError::StaleButton,
            UserError::DialogExpired,
            UserError::FileTooLarge { max_bytes: 1 },
        ];
        for lang in Lang::ALL {
            for error in errors {
                let text = failure_text(lang, UserFacing::Error(error)).unwrap();
                assert!(!text.trim().is_empty(), "{error:?}");
            }
        }
    }

    #[tokio::test]
    async fn failed_error_reply_does_not_fail_update() {
        let fake = FakeTelegram::shared();
        fake.fail_always(Method::SendText, None, ApiError::transient("network"));
        let deps = deps_with(&fake).await;
        let update = message_update(1, private_chat(42), user(42, "ru"), "/start");
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let result = guard(&update, &deps, |ctx| async move {
            seen.fetch_add(1, Ordering::SeqCst);
            ctx.deps
                .telegram
                .send_text(ChatId(42), &Html::text("x"), SendOptions::new())
                .await
                .map(|_| ())
                .map_err(|e| AppError::internal("test.send", e))
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(fake.call_count(Method::SendText), 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handled_updates_log_no_personal_data() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let (capture, _guard) = capture_logs(LogFormat::Text);
        run(
            &deps,
            message_update(1, private_chat(42), user(42, "ru"), SECRET_TEXT),
        )
        .await;
        run(
            &deps,
            message_update(2, group_chat(-100), user(7, "ru"), SECRET_TEXT),
        )
        .await;
        run(&deps, callback_update(3, group_chat(-100), SECRET_TEXT)).await;
        let logs = capture.contents();
        assert!(logs.contains("update_kind"), "{logs}");
        assert!(!logs.contains(SECRET_TEXT), "{logs}");
        assert!(!logs.contains(USER_NAME), "{logs}");
    }

    #[test]
    fn commands_parse_lowercase_only_known() {
        assert_eq!(
            Command::parse("/start", "test_bot").ok(),
            Some(Command::Start(String::new()))
        );
        assert_eq!(
            Command::parse("/help@test_bot", "test_bot").ok(),
            Some(Command::Help)
        );
        assert!(Command::parse("/nonexistent", "test_bot").is_err());
        assert!(Command::parse("/help@other_bot", "test_bot").is_err());
    }

    #[test]
    fn update_kind_names() {
        let msg = message_update(1, private_chat(1), user(1, "ru"), "x");
        assert_eq!(update_kind_name(&msg), "message");
        let cb = callback_update(2, private_chat(1), "x");
        assert_eq!(update_kind_name(&cb), "callback_query");
        let member = my_chat_member_update(3, group_chat(-1));
        assert_eq!(update_kind_name(&member), "my_chat_member");
    }

    #[test]
    fn callback_answer_last_setter_wins() {
        let answer = CallbackAnswer::new();
        assert_eq!(answer.get(), (None, false));
        answer.alert("a");
        let clone = answer.clone();
        clone.notice("b");
        assert_eq!(answer.get(), (Some("b".to_owned()), false));
    }

    #[tokio::test]
    async fn cancel_button_removes_only_pressers_dialog() {
        let h = Harness::new().await;
        let chat = -100_321;
        h.ensure_chat(chat).await;
        let own = DialogKey::user(chat, 7);
        let other = DialogKey::user(chat, 8);
        h.start_dialog(own, Dialog::SettingsTz).await;
        h.start_dialog(other, Dialog::SettingsTz).await;
        h.run(kit::callback(1, kit::group(chat), 7, "v1:cancel"))
            .await;
        h.run(kit::callback(2, kit::group(chat), 7, "v1:cancel"))
            .await;
        let first = h
            .fake
            .callback_answers_for(&CallbackQueryId("cbq1".to_owned()));
        let second = h
            .fake
            .callback_answers_for(&CallbackQueryId("cbq2".to_owned()));
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        assert_eq!(
            first[0].text.as_deref(),
            Some(text_of(Lang::Ru, Key::DialogCancelled).as_str())
        );
        assert!(!first[0].alert);
        assert_eq!(
            second[0].text.as_deref(),
            Some(text_of(Lang::Ru, Key::NothingToCancel).as_str())
        );
        assert!(h.dialog(own).await.into_active().is_none());
        assert!(h.dialog(other).await.into_active().is_some());
        assert_eq!(h.fake.get_chat_member_calls(), 0);
        assert!(h.fake.sent().is_empty());
    }

    #[tokio::test]
    async fn callback_flood_answers_each_query_once() {
        let h = Harness::new().await;
        h.fake
            .set_default_member_status(MemberStatus::Administrator);
        for id in 1..=40 {
            h.run(kit::callback(id, kit::group(-100_321), 7, "v1:me"))
                .await;
        }
        let answers = h.fake.callback_answers();
        assert_eq!(answers.len(), 40);
        for id in 1..=40 {
            let query = CallbackQueryId(format!("cbq{id}"));
            assert_eq!(h.fake.callback_answers_for(&query).len(), 1);
        }
        let limited = text_of(Lang::Ru, Key::RateLimited).replace("{seconds}", "60");
        let stale = text_of(Lang::Ru, Key::ButtonExpired);
        let count = |text: &str| {
            answers
                .iter()
                .filter(|a| a.text.as_deref() == Some(text) && a.alert)
                .count()
        };
        assert_eq!(count(&stale), 10, "burst of the per-user quota");
        assert_eq!(count(&limited), 30);
    }

    #[tokio::test]
    async fn user_flood_in_group_is_dropped_silently() {
        let h = Harness::new().await;
        for id in 1..=40 {
            h.run(kit::message(
                id,
                kit::group(-100_321),
                kit::user(7),
                SECRET_TEXT,
            ))
            .await;
        }
        assert!(h.fake.calls().is_empty());
        assert_eq!(h.deps.rate_limit.limited_total(), 30);
    }

    #[tokio::test]
    async fn deps_with_config_applies_limits_and_maintainers() {
        let fake = FakeTelegram::shared();
        let deps = deps_with(&fake).await;
        let text = "maintainers = [77]\n\
                    [limits]\ndialog_ttl_seconds = 120\n\
                    [rate_limit]\nper_user_burst = 2\n\
                    [defaults]\nlanguage = \"en\"\n";
        let env = crate::config::EnvSnapshot::from_pairs([("BIRTHDAY_BOT_TOKEN", "1:x")]);
        let config = match Config::parse(text, &env) {
            Ok(config) => config,
            Err(error) => panic!("config: {error}"),
        };
        let deps = deps.with_config(&config);
        assert!(deps.is_maintainer(&Actor::User(UserId(77))));
        assert!(!deps.is_maintainer(&Actor::User(UserId(78))));
        assert!(!deps.is_maintainer(&Actor::AnonymousAdmin));
        assert_eq!(
            deps.dialog_ttl,
            DialogTtl::from_seconds(std::num::NonZeroU32::new(120).unwrap())
        );
        assert_eq!(deps.default_lang, Lang::En);
        assert_eq!(deps.chat_defaults.language, Lang::En);
        let chat = ChatId(1);
        let user = Some(UserId(1));
        assert!(matches!(
            deps.rate_limit.check_user(chat, user),
            crate::rate_limit::Decision::Allowed
        ));
        assert!(matches!(
            deps.rate_limit.check_user(chat, user),
            crate::rate_limit::Decision::Allowed
        ));
        assert!(!matches!(
            deps.rate_limit.check_user(chat, user),
            crate::rate_limit::Decision::Allowed
        ));
    }
}
