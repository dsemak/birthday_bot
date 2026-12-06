//! TTL cache of chat roles from `getChatMember`.
//!
//! Failed lookups are not cached, so the policy fails closed. Every invalidation bumps a
//! generation, and a lookup that raced with one returns its role without caching it.
//! Without admin rights the bot gets no `chat_member` updates, so a demoted admin may keep
//! the cached role for up to the privileged TTL.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use teloxide::types::{ChatId, UserId};

use crate::clock::{Monotonic, SharedClock};
use crate::telegram::{MemberStatus, TelegramApi};

use super::{authorize, requires_role, Actor, AuthRequest, Decision, Role, RoleLookup};

/// TTL of a cached creator/administrator role.
const PRIVILEGED_TTL: Duration = Duration::from_secs(120);

/// TTL of every other role; short, so a newly promoted admin gets rights quickly.
const OTHER_TTL: Duration = Duration::from_secs(30);

/// Default maximum number of cached entries.
const MAX_ENTRIES: usize = 50_000;

/// Maps the Bot API member status to the policy's [`Role`]; banned is [`Role::Left`].
pub const fn role_from_status(status: MemberStatus) -> Role {
    match status {
        MemberStatus::Owner => Role::Owner,
        MemberStatus::Administrator => Role::Admin,
        MemberStatus::Member => Role::Member,
        MemberStatus::Restricted => Role::Restricted,
        MemberStatus::Left | MemberStatus::Banned => Role::Left,
    }
}

/// Limits of the [`RoleCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    /// TTL for [`Role::Owner`] and [`Role::Admin`].
    pub privileged_ttl: Duration,
    /// TTL for every other role.
    pub other_ttl: Duration,
    /// Maximum number of entries; at least one entry is always kept.
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            privileged_ttl: PRIVILEGED_TTL,
            other_ttl: OTHER_TTL,
            max_entries: MAX_ENTRIES,
        }
    }
}

impl CacheConfig {
    /// TTL of an entry holding `role`.
    pub const fn ttl(&self, role: Role) -> Duration {
        if role.is_privileged() {
            self.privileged_ttl
        } else {
            self.other_ttl
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    role: Role,
    fetched_at: Monotonic,
}

/// State behind the cache mutex.
#[derive(Default)]
struct Inner {
    entries: HashMap<(ChatId, UserId), Entry>,
    /// Bumped by every invalidation; a lookup from an older generation is not cached.
    generation: u64,
}

/// In-memory cache `(chat, user) → role` shared by all handlers.
pub struct RoleCache {
    inner: Mutex<Inner>,
    clock: SharedClock,
    config: CacheConfig,
}

impl fmt::Debug for RoleCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Entries are not printed: the cache can hold 50 000 user ids.
        f.debug_struct("RoleCache")
            .field("len", &self.len())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl RoleCache {
    /// Creates a cache with the default limits.
    pub fn new(clock: SharedClock) -> Self {
        Self::with_config(clock, CacheConfig::default())
    }

    /// Creates a cache with explicit limits.
    pub fn with_config(clock: SharedClock, config: CacheConfig) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            clock,
            config,
        }
    }

    /// Returns the cached role if it has not expired.
    pub fn get(&self, chat: ChatId, user: UserId) -> Option<Role> {
        let now = self.clock.now_monotonic();
        let mut inner = self.lock();
        let entry = inner.entries.get(&(chat, user)).copied()?;
        if entry
            .fetched_at
            .is_expired(self.config.ttl(entry.role), now)
        {
            inner.entries.remove(&(chat, user));
            None
        } else {
            Some(entry.role)
        }
    }

    /// Current invalidation generation (taken before a `getChatMember`).
    fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Stores `role` only if no invalidation happened since `generation`; `true` if cached.
    fn insert_if_generation(
        &self,
        chat: ChatId,
        user: UserId,
        role: Role,
        generation: u64,
    ) -> bool {
        let mut inner = self.lock();
        if inner.generation != generation {
            return false;
        }
        self.store(&mut inner, chat, user, role);
        true
    }

    fn store(&self, inner: &mut Inner, chat: ChatId, user: UserId, role: Role) {
        let now = self.clock.now_monotonic();
        if !inner.entries.contains_key(&(chat, user)) {
            self.make_room(&mut inner.entries, now);
        }
        inner.entries.insert(
            (chat, user),
            Entry {
                role,
                fetched_at: now,
            },
        );
    }

    /// Returns the role from the cache or, on a miss, from `getChatMember`.
    ///
    /// An API error gives [`RoleLookup::Failed`] and is not cached.
    pub async fn lookup(&self, api: &dyn TelegramApi, chat: ChatId, user: UserId) -> RoleLookup {
        if let Some(role) = self.get(chat, user) {
            return RoleLookup::Known(role);
        }
        let generation = self.generation();
        match api.get_chat_member(chat, user).await {
            Ok(status) => {
                let role = role_from_status(status);
                self.insert_if_generation(chat, user, role, generation);
                RoleLookup::Known(role)
            }
            Err(error) => {
                tracing::warn!(
                    event = "auth_role_lookup_failed",
                    chat_id = chat.0,
                    user_id = user.0,
                    code = error.code(),
                    "getChatMember failed, rights not checked"
                );
                RoleLookup::Failed
            }
        }
    }

    /// Forgets the role of `user` in `chat` (`chat_member` update).
    pub fn invalidate(&self, chat: ChatId, user: UserId) {
        let mut inner = self.lock();
        inner.generation = inner.generation.wrapping_add(1);
        inner.entries.remove(&(chat, user));
    }

    /// Forgets every role in `chat` (`my_chat_member`, or both ids on group migration).
    pub fn invalidate_chat(&self, chat: ChatId) {
        let mut inner = self.lock();
        inner.generation = inner.generation.wrapping_add(1);
        inner
            .entries
            .retain(|(entry_chat, _), _| *entry_chat != chat);
    }

    /// Number of entries, including expired ones not yet evicted.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Frees one slot: an expired entry first, otherwise the oldest one.
    fn make_room(&self, entries: &mut HashMap<(ChatId, UserId), Entry>, now: Monotonic) {
        let max = self.config.max_entries.max(1);
        if entries.len() < max {
            return;
        }
        let config = self.config;
        entries.retain(|_, entry| !entry.fetched_at.is_expired(config.ttl(entry.role), now));
        while entries.len() >= max {
            let oldest = entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
                .map(|(key, _)| *key);
            match oldest {
                Some(key) => {
                    entries.remove(&key);
                }
                None => break,
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Each write is a single statement, so state behind a poisoned lock is consistent.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Decides `request`, looking up the role only when [`requires_role`] says so.
///
/// API errors give [`Decision::RetryLater`].
pub async fn authorize_cached(
    cache: &RoleCache,
    api: &dyn TelegramApi,
    request: &AuthRequest,
) -> Decision {
    let role = match request.actor {
        Actor::User(user) if requires_role(request) => {
            cache.lookup(api, request.chat_id, user).await
        }
        Actor::User(_) | Actor::AnonymousAdmin | Actor::ForeignChannel | Actor::Unknown => {
            RoleLookup::NotRequested
        }
    };
    authorize(request, role)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::auth::{Action, ChatKind, DenyReason};
    use crate::clock::FakeClock;
    use crate::telegram::errors::{codes, ApiError};
    use crate::telegram::fake::{FakeTelegram, Method};

    const GROUP: ChatId = ChatId(-100_123);
    const OTHER_GROUP: ChatId = ChatId(-100_456);
    const ADMIN: UserId = UserId(1_001);
    const MEMBER: UserId = UserId(1_002);

    fn setup() -> (FakeClock, Arc<FakeTelegram>, RoleCache) {
        let clock = FakeClock::new(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());
        let cache = RoleCache::new(clock.shared());
        (clock, FakeTelegram::shared(), cache)
    }

    /// Caches `role` the way a fresh `getChatMember` answer is cached.
    fn seed(cache: &RoleCache, chat: ChatId, user: UserId, role: Role) {
        assert!(cache.insert_if_generation(chat, user, role, cache.generation()));
    }

    fn group_request(user: UserId, action: Action) -> AuthRequest {
        AuthRequest {
            chat_id: GROUP,
            kind: ChatKind::Supergroup,
            actor: Actor::User(user),
            action,
            is_maintainer: false,
        }
    }

    #[tokio::test]
    async fn ten_admin_commands_in_a_minute_cost_one_call() {
        let (clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        for _ in 0..10 {
            let decision =
                authorize_cached(&cache, fake.as_ref(), &group_request(ADMIN, Action::Mutate))
                    .await;
            assert_eq!(decision, Decision::Allow);
            clock.advance(Duration::from_secs(6));
        }
        assert_eq!(fake.get_chat_member_calls(), 1);
    }

    #[tokio::test]
    async fn private_anonymous_and_foreign_actors_cost_no_calls() {
        let (_clock, fake, cache) = setup();
        let private = AuthRequest {
            chat_id: ChatId(1_001),
            kind: ChatKind::Private,
            actor: Actor::User(ADMIN),
            action: Action::Mutate,
            is_maintainer: false,
        };
        assert!(authorize_cached(&cache, fake.as_ref(), &private)
            .await
            .is_allowed());
        for actor in [Actor::AnonymousAdmin, Actor::ForeignChannel, Actor::Unknown] {
            let mut req = group_request(ADMIN, Action::Forget);
            req.actor = actor;
            let _ = authorize_cached(&cache, fake.as_ref(), &req).await;
        }
        let maint = AuthRequest {
            is_maintainer: true,
            ..group_request(ADMIN, Action::Maintainer)
        };
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &maint).await,
            Decision::Deny(DenyReason::NotMaintainer)
        );
        assert_eq!(fake.get_chat_member_calls(), 0);
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn member_role_lives_30s_admin_role_120s() {
        let (clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Owner);
        fake.set_member_status(GROUP, MEMBER, MemberStatus::Member);
        assert_eq!(
            cache.lookup(fake.as_ref(), GROUP, ADMIN).await,
            RoleLookup::Known(Role::Owner)
        );
        assert_eq!(
            cache.lookup(fake.as_ref(), GROUP, MEMBER).await,
            RoleLookup::Known(Role::Member)
        );
        assert_eq!(fake.get_chat_member_calls(), 2);

        clock.advance(Duration::from_secs(29));
        assert_eq!(cache.get(GROUP, MEMBER), Some(Role::Member));
        clock.advance(Duration::from_secs(1));
        assert_eq!(cache.get(GROUP, MEMBER), None, "30 s TTL for members");
        assert_eq!(cache.get(GROUP, ADMIN), Some(Role::Owner));

        clock.advance(Duration::from_secs(89));
        assert_eq!(cache.get(GROUP, ADMIN), Some(Role::Owner));
        clock.advance(Duration::from_secs(1));
        assert_eq!(cache.get(GROUP, ADMIN), None, "120 s TTL for admins");
    }

    #[tokio::test]
    async fn demoted_admin_loses_rights_within_120s() {
        let (clock, fake, cache) = setup();
        // The bot is not an admin: no `chat_member` update arrives.
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        let req = group_request(ADMIN, Action::Mutate);
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::Allow
        );
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Member);

        clock.advance(Duration::from_secs(119));
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::Allow,
            "accepted window: cached admin role"
        );
        assert_eq!(fake.get_chat_member_calls(), 1);

        clock.advance(Duration::from_secs(2)); // 121 s after the last lookup
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::Deny(DenyReason::NotAdmin)
        );
        assert_eq!(fake.get_chat_member_calls(), 2);
    }

    #[tokio::test]
    async fn chat_member_update_invalidates_and_next_check_denies() {
        let (_clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        let req = group_request(ADMIN, Action::Settings);
        assert!(authorize_cached(&cache, fake.as_ref(), &req)
            .await
            .is_allowed());
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Member);
        cache.invalidate(GROUP, ADMIN);
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::Deny(DenyReason::NotAdmin)
        );
        assert_eq!(fake.get_chat_member_calls(), 2);
    }

    #[tokio::test]
    async fn my_chat_member_invalidates_whole_chat_only() {
        let (_clock, fake, cache) = setup();
        seed(&cache, GROUP, ADMIN, Role::Admin);
        seed(&cache, GROUP, MEMBER, Role::Member);
        seed(&cache, OTHER_GROUP, ADMIN, Role::Admin);
        cache.invalidate_chat(GROUP);
        assert_eq!(cache.get(GROUP, ADMIN), None);
        assert_eq!(cache.get(GROUP, MEMBER), None);
        assert_eq!(cache.get(OTHER_GROUP, ADMIN), Some(Role::Admin));
        assert_eq!(cache.len(), 1);
        assert_eq!(fake.get_chat_member_calls(), 0);
    }

    /// Runs `during` while a `getChatMember` answer is known but not yet returned.
    struct RacingApi {
        inner: Arc<FakeTelegram>,
        during: Box<dyn Fn() + Send + Sync>,
    }

    impl fmt::Debug for RacingApi {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("RacingApi").finish_non_exhaustive()
        }
    }

    impl TelegramApi for RacingApi {
        fn send_text<'a>(
            &'a self,
            chat: ChatId,
            text: &'a crate::telegram::Html,
            options: crate::telegram::SendOptions,
        ) -> crate::telegram::api::ApiFuture<'a, teloxide::types::MessageId> {
            self.inner.send_text(chat, text, options)
        }

        fn edit_text<'a>(
            &'a self,
            chat: ChatId,
            message: teloxide::types::MessageId,
            text: &'a crate::telegram::Html,
            keyboard: Option<crate::telegram::InlineKeyboard>,
        ) -> crate::telegram::api::ApiFuture<'a, ()> {
            self.inner.edit_text(chat, message, text, keyboard)
        }

        fn answer_callback<'a>(
            &'a self,
            query: &'a teloxide::types::CallbackQueryId,
            text: Option<&'a str>,
            alert: bool,
        ) -> crate::telegram::api::ApiFuture<'a, ()> {
            self.inner.answer_callback(query, text, alert)
        }

        fn get_chat_member(
            &self,
            chat: ChatId,
            user: UserId,
        ) -> crate::telegram::api::ApiFuture<'_, MemberStatus> {
            Box::pin(async move {
                let answer = self.inner.get_chat_member(chat, user).await;
                (self.during)();
                answer
            })
        }

        fn send_document<'a>(
            &'a self,
            chat: ChatId,
            file_name: &'a str,
            bytes: Vec<u8>,
        ) -> crate::telegram::api::ApiFuture<'a, teloxide::types::MessageId> {
            self.inner.send_document(chat, file_name, bytes)
        }

        fn set_my_commands<'a>(
            &'a self,
            scope: teloxide::types::BotCommandScope,
            lang: Option<crate::i18n::Lang>,
            commands: &'a [teloxide::types::BotCommand],
        ) -> crate::telegram::api::ApiFuture<'a, ()> {
            self.inner.set_my_commands(scope, lang, commands)
        }

        fn get_file_meta<'a>(
            &'a self,
            file_id: &'a teloxide::types::FileId,
        ) -> crate::telegram::api::ApiFuture<'a, crate::telegram::api::FileInfo> {
            self.inner.get_file_meta(file_id)
        }

        fn download<'a>(
            &'a self,
            path: &'a str,
            limit: u64,
        ) -> crate::telegram::api::ApiFuture<'a, Vec<u8>> {
            self.inner.download(path, limit)
        }
    }

    async fn lookup_racing_with(invalidate: fn(&RoleCache)) {
        let (clock, fake, _) = setup();
        let cache = Arc::new(RoleCache::new(clock.shared()));
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        let racing = RacingApi {
            inner: Arc::clone(&fake),
            during: {
                let cache = Arc::clone(&cache);
                Box::new(move || invalidate(&cache))
            },
        };
        // The answer fetched before the demotion is still returned...
        assert_eq!(
            cache.lookup(&racing, GROUP, ADMIN).await,
            RoleLookup::Known(Role::Admin)
        );
        // ...but not cached: the next check asks the API again.
        assert_eq!(cache.len(), 0, "raced answer must not be cached");
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Member);
        assert_eq!(
            cache.lookup(fake.as_ref(), GROUP, ADMIN).await,
            RoleLookup::Known(Role::Member)
        );
        assert_eq!(fake.get_chat_member_calls(), 2);
        assert_eq!(cache.get(GROUP, ADMIN), Some(Role::Member));
    }

    #[tokio::test]
    async fn invalidate_during_lookup_is_not_cached() {
        lookup_racing_with(|cache| cache.invalidate(GROUP, ADMIN)).await;
    }

    #[tokio::test]
    async fn invalidate_chat_during_lookup_is_not_cached() {
        // Migration invalidates the new chat from an update of the old one, in parallel.
        lookup_racing_with(|cache| cache.invalidate_chat(GROUP)).await;
    }

    #[tokio::test]
    async fn lookup_without_race_is_cached() {
        let (_clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        cache.invalidate(GROUP, MEMBER); // an earlier invalidation is harmless
        let _ = cache.lookup(fake.as_ref(), GROUP, ADMIN).await;
        assert_eq!(cache.get(GROUP, ADMIN), Some(Role::Admin));
    }

    #[tokio::test]
    async fn api_error_is_retry_later_and_not_cached() {
        let (_clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        fake.fail_next(
            Method::GetChatMember,
            Some(GROUP),
            ApiError::transient(codes::SERVER_ERROR),
            1,
        );
        let req = group_request(ADMIN, Action::Mutate);
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::RetryLater
        );
        assert_eq!(cache.len(), 0, "errors are never cached");
        // The next check asks the API again and succeeds.
        assert_eq!(
            authorize_cached(&cache, fake.as_ref(), &req).await,
            Decision::Allow
        );
        assert_eq!(fake.get_chat_member_calls(), 2);
    }

    #[tokio::test]
    async fn unavailable_get_chat_member_blocks_every_group_action() {
        let (_clock, fake, cache) = setup();
        fake.fail_always(
            Method::GetChatMember,
            None,
            ApiError::transient(codes::SERVER_ERROR),
        );
        for action in crate::auth::tests::ALL_ACTIONS {
            let decision =
                authorize_cached(&cache, fake.as_ref(), &group_request(ADMIN, action)).await;
            assert!(!decision.is_allowed(), "{action:?}");
        }
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn permanent_api_error_also_fails_closed() {
        let (_clock, fake, cache) = setup();
        fake.fail_next(
            Method::GetChatMember,
            None,
            ApiError::permanent(codes::USER_NOT_FOUND),
            1,
        );
        assert_eq!(
            cache.lookup(fake.as_ref(), GROUP, MEMBER).await,
            RoleLookup::Failed
        );
        assert_eq!(cache.len(), 0);
    }

    #[tokio::test]
    async fn presser_role_decides_anonymous_confirmation() {
        let (_clock, fake, cache) = setup();
        fake.set_member_status(GROUP, ADMIN, MemberStatus::Administrator);
        fake.set_member_status(GROUP, MEMBER, MemberStatus::Member);
        // The callback actor is query.from; nonce matching is the dialog's job.
        let admin =
            authorize_cached(&cache, fake.as_ref(), &group_request(ADMIN, Action::Forget)).await;
        assert_eq!(admin, Decision::Allow);
        let member = authorize_cached(
            &cache,
            fake.as_ref(),
            &group_request(MEMBER, Action::Forget),
        )
        .await;
        assert_eq!(member, Decision::Deny(DenyReason::NotAdmin));
        assert!(DenyReason::NotAdmin.notifies_user(), "alert for the member");
    }

    #[tokio::test]
    async fn overflow_evicts_expired_then_oldest() {
        let clock = FakeClock::new(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());
        let config = CacheConfig {
            max_entries: 3,
            ..CacheConfig::default()
        };
        let cache = RoleCache::with_config(clock.shared(), config);
        seed(&cache, GROUP, UserId(1), Role::Member); // expires at 30 s
        clock.advance(Duration::from_secs(1));
        seed(&cache, GROUP, UserId(2), Role::Admin);
        clock.advance(Duration::from_secs(1));
        seed(&cache, GROUP, UserId(3), Role::Admin);

        // Full of fresh entries: the oldest one goes.
        clock.advance(Duration::from_secs(1));
        seed(&cache, GROUP, UserId(4), Role::Admin);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(GROUP, UserId(1)), None);
        assert_eq!(cache.get(GROUP, UserId(2)), Some(Role::Admin));

        // An expired member entry is dropped before any fresh one.
        seed(&cache, GROUP, UserId(5), Role::Member);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.get(GROUP, UserId(2)), None, "oldest fresh entry");
        clock.advance(Duration::from_secs(30));
        seed(&cache, GROUP, UserId(6), Role::Admin);
        assert_eq!(
            cache.get(GROUP, UserId(5)),
            None,
            "expired entry went first"
        );
        assert_eq!(cache.get(GROUP, UserId(3)), Some(Role::Admin));
        assert_eq!(cache.get(GROUP, UserId(4)), Some(Role::Admin));
        assert_eq!(cache.get(GROUP, UserId(6)), Some(Role::Admin));
    }

    #[test]
    fn reinserting_existing_key_does_not_evict() {
        let clock = FakeClock::new(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());
        let config = CacheConfig {
            max_entries: 2,
            ..CacheConfig::default()
        };
        let cache = RoleCache::with_config(clock.shared(), config);
        seed(&cache, GROUP, UserId(1), Role::Admin);
        seed(&cache, GROUP, UserId(2), Role::Admin);
        seed(&cache, GROUP, UserId(1), Role::Member);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(GROUP, UserId(2)), Some(Role::Admin));
        assert_eq!(cache.get(GROUP, UserId(1)), Some(Role::Member));
    }

    #[test]
    fn member_status_maps_to_role() {
        let cases = [
            (MemberStatus::Owner, Role::Owner),
            (MemberStatus::Administrator, Role::Admin),
            (MemberStatus::Member, Role::Member),
            (MemberStatus::Restricted, Role::Restricted),
            (MemberStatus::Left, Role::Left),
            (MemberStatus::Banned, Role::Left),
        ];
        for (status, role) in cases {
            assert_eq!(role_from_status(status), role);
        }
    }

    #[test]
    fn debug_does_not_print_user_ids() {
        let clock = FakeClock::new(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap());
        let cache = RoleCache::new(clock.shared());
        seed(&cache, GROUP, UserId(987_654_321), Role::Admin);
        let printed = format!("{cache:?}");
        assert!(!printed.contains("987654321"), "{printed}");
        assert!(printed.contains("len: 1"));
    }
}
