//! In-memory incoming rate limit, checked before any storage access or
//! Telegram call.
//!
//! The per-user quota applies to every event with a sender; the per-chat
//! quota only to commands, callbacks and replies to the bot, so a busy group
//! cannot starve the admins' commands. State is lost on restart, which at
//! worst gives a user a fresh burst.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use governor::clock::Clock as GovernorClock;
use governor::middleware::NoOpMiddleware;
use governor::state::keyed::DefaultKeyedStateStore;
use governor::Quota;
use teloxide::types::{ChatId, UserId};
use thiserror::Error;

use crate::clock::SharedClock;
use crate::config::RateLimitConfig;

/// Minimum interval between two refusal notices to one user in one chat.
pub const NOTICE_INTERVAL: Duration = Duration::from_secs(60);

/// Feeds the bot clock's monotonic reading to `governor`.
#[derive(Clone)]
struct MonotonicClock(SharedClock);

impl GovernorClock for MonotonicClock {
    type Instant = Duration;

    fn now(&self) -> Duration {
        self.0.now_monotonic().elapsed_since_origin()
    }
}

type Keyed<K> =
    governor::RateLimiter<K, DefaultKeyedStateStore<K>, MonotonicClock, NoOpMiddleware<Duration>>;

/// Which quota refused an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LimitScope {
    /// Per-user quota.
    User,
    /// Per-chat quota.
    Chat,
}

impl LimitScope {
    /// Stable name for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Chat => "chat",
        }
    }
}

impl fmt::Display for LimitScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Outcome of [`RateLimiter::check_user`] and [`RateLimiter::check_chat`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a limited event must be dropped"]
pub enum Decision {
    /// The event may be processed.
    Allowed,
    /// Drop the event; a refusal may be sent only if
    /// [`RateLimiter::try_notice`] allows it.
    Limited(LimitScope),
}

/// A file import was refused: the previous one in the chat was too recent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("import rate limited, retry in {} s", round_up_to_secs(*.retry_after))]
pub struct ImportLimited {
    /// Time until the next import in this chat is accepted.
    pub retry_after: Duration,
}

impl ImportLimited {
    /// Wait in whole seconds, rounded up.
    pub fn retry_after_secs(&self) -> u64 {
        round_up_to_secs(self.retry_after)
    }
}

fn round_up_to_secs(wait: Duration) -> u64 {
    let secs = wait.as_secs();
    if wait.subsec_nanos() > 0 {
        secs.saturating_add(1)
    } else {
        secs
    }
}

/// In-memory incoming rate limiter, safe to share between handlers.
pub struct RateLimiter {
    per_user: Keyed<UserId>,
    per_chat: Keyed<ChatId>,
    import: Keyed<ChatId>,
    notice: Keyed<(ChatId, Option<UserId>)>,
    limited_total: AtomicU64,
}

impl fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimiter")
            .field("tracked_users", &self.per_user.len())
            .field("tracked_chats", &self.per_chat.len())
            .field("limited_total", &self.limited_total())
            .finish_non_exhaustive()
    }
}

impl RateLimiter {
    /// Creates a limiter with quotas from `[rate_limit]`.
    pub fn new(config: &RateLimitConfig, clock: SharedClock) -> Self {
        let clock = MonotonicClock(clock);
        let user_quota =
            Quota::per_minute(config.per_user_per_minute).allow_burst(config.per_user_burst);
        let chat_quota =
            Quota::per_minute(config.per_chat_per_minute).allow_burst(config.per_chat_burst);
        let import_quota = period_quota(Duration::from_secs(u64::from(
            config.import_interval_seconds.get(),
        )));
        let notice_quota = period_quota(NOTICE_INTERVAL);
        Self {
            per_user: build_keyed(user_quota, &clock),
            per_chat: build_keyed(chat_quota, &clock),
            import: build_keyed(import_quota, &clock),
            notice: build_keyed(notice_quota, &clock),
            limited_total: AtomicU64::new(0),
        }
    }

    /// First gate for every event: consumes one cell of the per-user quota.
    /// Events without a sender are always allowed; `chat` is only logged.
    pub fn check_user(&self, chat: ChatId, user: Option<UserId>) -> Decision {
        if let Some(user_id) = user {
            if self.per_user.check_key(&user_id).is_err() {
                return self.record_limited(chat, user, LimitScope::User);
            }
        }
        Decision::Allowed
    }

    /// Second gate, only for commands, callbacks and replies to the bot:
    /// consumes one cell of the per-chat quota. Call it after
    /// [`RateLimiter::check_user`], so one flooder cannot use up the whole
    /// chat's budget. `user` is only logged.
    pub fn check_chat(&self, chat: ChatId, user: Option<UserId>) -> Decision {
        if self.per_chat.check_key(&chat).is_err() {
            return self.record_limited(chat, user, LimitScope::Chat);
        }
        Decision::Allowed
    }

    /// Whether a limited event may be answered with a refusal; at most once per
    /// [`NOTICE_INTERVAL`] per user and chat. A `true` consumes the allowance.
    pub fn try_notice(&self, chat: ChatId, user: Option<UserId>) -> bool {
        self.notice.check_key(&(chat, user)).is_ok()
    }

    /// Accepts one file import per chat per `import_interval_seconds`.
    ///
    /// # Errors
    ///
    /// [`ImportLimited`] with the remaining wait.
    pub fn check_import(&self, chat: ChatId) -> Result<(), ImportLimited> {
        self.import.check_key(&chat).map_err(|not_until| {
            let retry_after = not_until.wait_time_from(self.import.clock().now());
            tracing::debug!(
                event = "rate_limited",
                chat_id = chat.0,
                scope = "import",
                retry_after_s = round_up_to_secs(retry_after),
                "file import refused by rate limit"
            );
            ImportLimited { retry_after }
        })
    }

    /// Events refused since process start (`/status` counter).
    pub fn limited_total(&self) -> u64 {
        self.limited_total.load(Ordering::Relaxed)
    }

    /// Forgets keys whose quota is full again, keeping memory bounded.
    pub fn retain_recent(&self) {
        self.per_user.retain_recent();
        self.per_chat.retain_recent();
        self.import.retain_recent();
        self.notice.retain_recent();
    }

    /// Number of keys tracked over all quotas.
    pub fn tracked_keys(&self) -> usize {
        self.per_user
            .len()
            .saturating_add(self.per_chat.len())
            .saturating_add(self.import.len())
            .saturating_add(self.notice.len())
    }

    fn record_limited(&self, chat: ChatId, user: Option<UserId>, scope: LimitScope) -> Decision {
        self.limited_total.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            event = "rate_limited",
            chat_id = chat.0,
            user_id = user.map(|u| u.0),
            scope = scope.as_str(),
            "event dropped by rate limit"
        );
        Decision::Limited(scope)
    }
}

fn build_keyed<K>(quota: Quota, clock: &MonotonicClock) -> Keyed<K>
where
    K: Clone + std::hash::Hash + Eq,
{
    governor::RateLimiter::new(quota, DefaultKeyedStateStore::default(), clock.clone())
}

/// Quota of one event per `period` with a burst of one.
fn period_quota(period: Duration) -> Quota {
    // `with_period` fails only for a zero period, which callers never pass;
    // the fallback stays panic-free and as strict as possible.
    Quota::with_period(period).unwrap_or_else(|| Quota::per_hour(NonZeroU32::MIN))
}

#[cfg(test)]
impl RateLimiter {
    /// Both gates in a row, as for a recognised command or callback.
    fn check(&self, chat: ChatId, user: Option<UserId>) -> Decision {
        match self.check_user(chat, user) {
            Decision::Allowed => self.check_chat(chat, user),
            limited @ Decision::Limited(_) => limited,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, FakeClock};
    use chrono::{TimeZone, Utc};
    use std::sync::Arc;

    const CHAT: ChatId = ChatId(-100_123);
    const OTHER_CHAT: ChatId = ChatId(-100_456);
    const USER: UserId = UserId(1001);
    const OTHER_USER: UserId = UserId(1002);

    fn clock() -> FakeClock {
        FakeClock::new(Utc.with_ymd_and_hms(2026, 3, 1, 12, 0, 0).unwrap())
    }

    fn config(user_rate: u32, user_burst: u32, chat_rate: u32, chat_burst: u32) -> RateLimitConfig {
        RateLimitConfig {
            per_user_per_minute: NonZeroU32::new(user_rate).unwrap(),
            per_user_burst: NonZeroU32::new(user_burst).unwrap(),
            per_chat_per_minute: NonZeroU32::new(chat_rate).unwrap(),
            per_chat_burst: NonZeroU32::new(chat_burst).unwrap(),
            import_interval_seconds: NonZeroU32::new(300).unwrap(),
        }
    }

    fn limiter(cfg: &RateLimitConfig, clock: &FakeClock) -> RateLimiter {
        RateLimiter::new(cfg, clock.shared())
    }

    /// Feeds `count` events at `step` intervals; returns offsets of accepted
    /// ones.
    fn flood(
        limiter: &RateLimiter,
        clock: &FakeClock,
        chat: ChatId,
        user: Option<UserId>,
        count: usize,
        step: Duration,
    ) -> Vec<Duration> {
        let start = clock.now_monotonic();
        let mut accepted = Vec::new();
        for _ in 0..count {
            if matches!(limiter.check(chat, user), Decision::Allowed) {
                accepted.push(clock.now_monotonic().saturating_since(start));
            }
            clock.advance(step);
        }
        accepted
    }

    /// Every window starting at an accepted event holds at most
    /// `burst + floor(rate·t/60)` events.
    fn assert_formula(accepted: &[Duration], rate: u32, burst: u32) {
        for (i, &start) in accepted.iter().enumerate() {
            for (j, &end) in accepted.iter().enumerate().skip(i) {
                let t = end.saturating_sub(start);
                let in_window = (j - i + 1) as u128;
                let bound = u128::from(burst) + u128::from(rate) * t.as_nanos() / 60_000_000_000;
                assert!(
                    in_window <= bound,
                    "{in_window} events in {t:?} exceed burst {burst} + rate {rate}/min"
                );
            }
        }
    }

    #[test]
    fn default_config_quotas_match_expected_values() {
        let cfg = RateLimitConfig::default();
        assert_eq!(cfg.per_user_per_minute.get(), 20);
        assert_eq!(cfg.per_user_burst.get(), 10);
        assert_eq!(cfg.per_chat_per_minute.get(), 60);
        assert_eq!(cfg.per_chat_burst.get(), 20);
        assert_eq!(cfg.import_interval_seconds.get(), 300);
    }

    #[test]
    fn burst_is_accepted_then_dropped() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for _ in 0..10 {
            assert_eq!(rl.check(CHAT, Some(USER)), Decision::Allowed);
        }
        assert_eq!(
            rl.check(CHAT, Some(USER)),
            Decision::Limited(LimitScope::User)
        );
        assert_eq!(rl.limited_total(), 1);
    }

    #[test]
    fn one_cell_replenishes_every_three_seconds() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for _ in 0..10 {
            assert!(matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
        }
        clock.advance(Duration::from_millis(2_999));
        assert!(!matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
        clock.advance(Duration::from_millis(1));
        assert!(matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
        assert!(!matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
    }

    #[test]
    fn formula_burst_plus_rate_holds_for_any_window() {
        for (rate, burst) in [(20, 10), (60, 20), (1, 1), (120, 5), (7, 30)] {
            for step_ms in [1_u64, 250, 1_000, 2_900, 3_100] {
                let clock = clock();
                let cfg = config(rate, burst, 10_000, 10_000);
                let rl = limiter(&cfg, &clock);
                let accepted = flood(
                    &rl,
                    &clock,
                    CHAT,
                    Some(USER),
                    1_000,
                    Duration::from_millis(step_ms),
                );
                assert!(!accepted.is_empty());
                assert_formula(&accepted, rate, burst);
            }
        }
    }

    #[test]
    fn flood_of_1000_commands_gives_at_most_30_in_first_minute() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let accepted = flood(
            &rl,
            &clock,
            CHAT,
            Some(USER),
            1_000,
            Duration::from_millis(100),
        );
        let first_minute = accepted
            .iter()
            .filter(|&&t| t <= Duration::from_secs(60))
            .count();
        assert!(first_minute <= 30, "{first_minute} events in first 60 s");
        // The limiter is not stricter than the quota either.
        assert_eq!(first_minute, 30);
        assert_formula(&accepted, 20, 10);
        assert_eq!(rl.limited_total(), (1_000 - accepted.len()) as u64);
    }

    #[test]
    fn instant_flood_of_1000_commands_accepts_only_burst() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let accepted = flood(&rl, &clock, CHAT, Some(USER), 1_000, Duration::ZERO);
        assert_eq!(accepted.len(), 10);
    }

    #[test]
    fn flood_gets_at_most_one_notice_per_minute() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let mut notices = Vec::new();
        let start = clock.now_monotonic();
        for _ in 0..1_000 {
            if !matches!(rl.check(CHAT, Some(USER)), Decision::Allowed)
                && rl.try_notice(CHAT, Some(USER))
            {
                notices.push(clock.now_monotonic().saturating_since(start));
            }
            clock.advance(Duration::from_millis(100));
        }
        assert!(!notices.is_empty());
        for pair in notices.windows(2) {
            assert!(pair[1] - pair[0] >= NOTICE_INTERVAL, "{notices:?}");
        }
        assert_eq!(notices.len(), 2);
    }

    #[test]
    fn notice_is_per_user_and_chat() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        assert!(rl.try_notice(CHAT, Some(USER)));
        assert!(!rl.try_notice(CHAT, Some(USER)));
        assert!(rl.try_notice(CHAT, Some(OTHER_USER)));
        assert!(rl.try_notice(OTHER_CHAT, Some(USER)));
        clock.advance(NOTICE_INTERVAL);
        assert!(rl.try_notice(CHAT, Some(USER)));
    }

    #[test]
    fn users_have_independent_quotas() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let a = flood(&rl, &clock, CHAT, Some(USER), 50, Duration::ZERO);
        let b = flood(&rl, &clock, CHAT, Some(OTHER_USER), 50, Duration::ZERO);
        assert_eq!(a.len(), 10);
        assert_eq!(b.len(), 10);
    }

    #[test]
    fn chat_quota_caps_many_users() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let mut allowed = 0;
        let mut chat_limited = 0;
        for user in 0..10 {
            for _ in 0..5 {
                match rl.check(CHAT, Some(UserId(2_000 + user))) {
                    Decision::Allowed => allowed += 1,
                    Decision::Limited(LimitScope::Chat) => chat_limited += 1,
                    Decision::Limited(LimitScope::User) => {}
                }
            }
        }
        assert_eq!(allowed, 20);
        assert_eq!(chat_limited, 30);
        assert!(matches!(
            rl.check(OTHER_CHAT, Some(UserId(3_000))),
            Decision::Allowed
        ));
    }

    #[test]
    fn chat_quota_formula_holds_for_many_users() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let start = clock.now_monotonic();
        let mut accepted = Vec::new();
        for i in 0..3_000_u64 {
            if matches!(rl.check(CHAT, Some(UserId(i % 100))), Decision::Allowed) {
                accepted.push(clock.now_monotonic().saturating_since(start));
            }
            clock.advance(Duration::from_millis(50));
        }
        assert_formula(&accepted, 60, 20);
        let first_minute = accepted
            .iter()
            .filter(|&&t| t <= Duration::from_secs(60))
            .count();
        assert!(first_minute <= 80, "{first_minute}");
    }

    #[test]
    fn flooding_user_does_not_consume_chat_budget() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let flooded = flood(&rl, &clock, CHAT, Some(USER), 1_000, Duration::ZERO);
        assert_eq!(flooded.len(), 10);
        // The chat burst is 20, the flooder used 10: others still get 10.
        let others: usize = (0..20)
            .filter(|i| matches!(rl.check(CHAT, Some(UserId(5_000 + i))), Decision::Allowed))
            .count();
        assert_eq!(others, 10);
    }

    #[test]
    fn event_without_sender_uses_chat_quota_only() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let accepted = flood(&rl, &clock, CHAT, None, 100, Duration::ZERO);
        assert_eq!(accepted.len(), 20);
        assert_eq!(rl.check(CHAT, None), Decision::Limited(LimitScope::Chat));
    }

    #[test]
    fn import_once_per_interval_per_chat() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        assert_eq!(rl.check_import(CHAT), Ok(()));
        let err = rl.check_import(CHAT).unwrap_err();
        assert_eq!(err.retry_after, Duration::from_secs(300));
        assert_eq!(err.retry_after_secs(), 300);
        assert_eq!(rl.check_import(OTHER_CHAT), Ok(()));

        clock.advance(Duration::from_millis(299_500));
        let err = rl.check_import(CHAT).unwrap_err();
        assert_eq!(err.retry_after, Duration::from_millis(500));
        assert_eq!(err.retry_after_secs(), 1);
        assert_eq!(err.to_string(), "import rate limited, retry in 1 s");

        clock.advance(Duration::from_millis(500));
        assert_eq!(rl.check_import(CHAT), Ok(()));
    }

    #[test]
    fn import_interval_follows_config() {
        let clock = clock();
        let cfg = RateLimitConfig {
            import_interval_seconds: NonZeroU32::new(10).unwrap(),
            ..RateLimitConfig::default()
        };
        let rl = limiter(&cfg, &clock);
        assert!(rl.check_import(CHAT).is_ok());
        clock.advance(Duration::from_secs(9));
        assert!(rl.check_import(CHAT).is_err());
        clock.advance(Duration::from_secs(1));
        assert!(rl.check_import(CHAT).is_ok());
    }

    #[test]
    fn import_limit_does_not_touch_event_quotas() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        assert!(rl.check_import(CHAT).is_ok());
        assert_eq!(
            flood(&rl, &clock, CHAT, Some(USER), 50, Duration::ZERO).len(),
            10
        );
    }

    #[test]
    fn wall_clock_jump_does_not_refill_quota() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for _ in 0..10 {
            assert!(matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
        }
        clock.set_utc(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
        assert!(!matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
        assert!(rl.check_import(CHAT).is_ok());
        clock.set_utc(Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap());
        assert!(rl.check_import(CHAT).is_err());
    }

    #[test]
    fn retain_recent_forgets_idle_keys() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for user in 0..100 {
            assert!(matches!(
                rl.check(ChatId(user), Some(UserId(user as u64))),
                Decision::Allowed
            ));
        }
        assert!(rl.check_import(CHAT).is_ok());
        assert!(rl.try_notice(CHAT, Some(USER)));
        assert!(rl.tracked_keys() >= 200);
        // Long enough for every quota (import: 300 s) to be full again.
        clock.advance(Duration::from_secs(3_600));
        rl.retain_recent();
        assert_eq!(rl.tracked_keys(), 0);
        assert_eq!(
            flood(&rl, &clock, CHAT, Some(USER), 50, Duration::ZERO).len(),
            10
        );
    }

    #[test]
    fn retain_recent_keeps_active_keys() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let _ = flood(&rl, &clock, CHAT, Some(USER), 50, Duration::ZERO);
        rl.retain_recent();
        assert!(!matches!(rl.check(CHAT, Some(USER)), Decision::Allowed));
    }

    #[test]
    fn limiter_is_shareable_across_threads() {
        let clock = clock();
        let rl = Arc::new(limiter(&RateLimitConfig::default(), &clock));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let rl = Arc::clone(&rl);
                std::thread::spawn(move || {
                    (0..100)
                        .filter(|_| matches!(rl.check(CHAT, Some(USER)), Decision::Allowed))
                        .count()
                })
            })
            .collect();
        let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(total, 10);
        assert_eq!(rl.limited_total(), 790);
    }

    #[test]
    fn debug_output_has_only_counters() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        let _ = rl.check(CHAT, Some(USER));
        let text = format!("{rl:?}");
        assert!(text.contains("tracked_users: 1"), "{text}");
        assert!(!text.contains("1001"), "{text}");
    }

    #[test]
    fn plain_group_messages_do_not_starve_admin_command() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for i in 0..100 {
            assert!(matches!(
                rl.check_user(CHAT, Some(UserId(7_000 + i))),
                Decision::Allowed
            ));
        }
        assert!(matches!(rl.check_user(CHAT, None), Decision::Allowed));
        assert!(matches!(rl.check_user(CHAT, Some(USER)), Decision::Allowed));
        assert_eq!(rl.check_chat(CHAT, Some(USER)), Decision::Allowed);
        assert_eq!(rl.limited_total(), 0);
    }

    #[test]
    fn check_user_does_not_consume_chat_quota() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for i in 0..1_000 {
            let _ = rl.check_user(CHAT, Some(UserId(8_000 + i)));
        }
        let accepted = (0..100)
            .filter(|_| matches!(rl.check_chat(CHAT, None), Decision::Allowed))
            .count();
        assert_eq!(accepted, 20, "full chat burst left");
    }

    #[test]
    fn check_chat_does_not_consume_user_quota() {
        let clock = clock();
        let rl = limiter(&RateLimitConfig::default(), &clock);
        for _ in 0..20 {
            let _ = rl.check_chat(CHAT, Some(USER));
        }
        assert_eq!(
            rl.check_chat(CHAT, Some(USER)),
            Decision::Limited(LimitScope::Chat)
        );
        let accepted = (0..50)
            .filter(|_| matches!(rl.check_user(OTHER_CHAT, Some(USER)), Decision::Allowed))
            .count();
        assert_eq!(accepted, 10, "full user burst left");
    }

    #[test]
    fn scope_names_are_stable() {
        assert_eq!(LimitScope::User.to_string(), "user");
        assert_eq!(LimitScope::Chat.as_str(), "chat");
    }
}
