//! Source of time for the whole bot.
//!
//! Components take time only from a [`SharedClock`], never from `Utc::now()`
//! or `Instant::now()`, so time-dependent logic is testable. Wall-clock time
//! may jump and drives calendar logic; the monotonic reading drives TTLs.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

/// Shared clock handle injected into services and handlers.
pub type SharedClock = Arc<dyn Clock>;

/// Source of the current time.
pub trait Clock: Send + Sync + fmt::Debug {
    /// Current wall-clock time in UTC; may jump.
    fn now_utc(&self) -> DateTime<Utc>;

    /// Current monotonic reading; non-decreasing for one clock.
    fn now_monotonic(&self) -> Monotonic;
}

/// Time elapsed since an arbitrary, clock-specific origin.
///
/// Unlike [`std::time::Instant`], a fake clock can produce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Monotonic(Duration);

impl Monotonic {
    /// Time elapsed since the clock origin.
    pub const fn elapsed_since_origin(self) -> Duration {
        self.0
    }

    /// Time from `earlier` to `self`, or zero if `earlier` is later.
    pub fn saturating_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// Whether at least `ttl` has passed by `now`; a zero TTL is always expired.
    pub fn is_expired(self, ttl: Duration, now: Self) -> bool {
        now.saturating_since(self) >= ttl
    }
}

/// Production clock backed by the operating system.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// Creates a clock whose monotonic origin is now.
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// Creates a system clock as a [`SharedClock`].
    pub fn shared() -> SharedClock {
        Arc::new(Self::new())
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }

    fn now_monotonic(&self) -> Monotonic {
        Monotonic(self.origin.elapsed())
    }
}

#[cfg(test)]
pub use fake::FakeClock;

#[cfg(test)]
mod fake {
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use chrono::{DateTime, TimeDelta, Utc};

    use super::{Clock, Monotonic, SharedClock};

    /// Hand-driven clock for tests; clones share the same time.
    #[derive(Debug, Clone)]
    pub struct FakeClock {
        state: Arc<Mutex<State>>,
    }

    #[derive(Debug)]
    struct State {
        utc: DateTime<Utc>,
        monotonic: Monotonic,
    }

    impl FakeClock {
        /// Creates a clock at `utc` with the monotonic reading at its origin.
        pub fn new(utc: DateTime<Utc>) -> Self {
            Self {
                state: Arc::new(Mutex::new(State {
                    utc,
                    monotonic: Monotonic(Duration::ZERO),
                })),
            }
        }

        /// Returns a [`SharedClock`] that shares time with `self`.
        pub fn shared(&self) -> SharedClock {
            Arc::new(self.clone())
        }

        /// Moves both readings forward; the wall clock saturates instead of
        /// overflowing.
        pub fn advance(&self, step: Duration) {
            let mut state = self.lock();
            let delta = TimeDelta::from_std(step).unwrap_or(TimeDelta::MAX);
            state.utc = state
                .utc
                .checked_add_signed(delta)
                .unwrap_or(DateTime::<Utc>::MAX_UTC);
            state.monotonic = Monotonic(state.monotonic.0.saturating_add(step));
        }

        /// Sets the wall clock (like an NTP correction); the monotonic reading
        /// stays.
        pub fn set_utc(&self, utc: DateTime<Utc>) {
            self.lock().utc = utc;
        }

        fn lock(&self) -> MutexGuard<'_, State> {
            // The state is always consistent, so a poisoned lock is safe to reuse.
            self.state.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl Clock for FakeClock {
        fn now_utc(&self) -> DateTime<Utc> {
            self.lock().utc
        }

        fn now_monotonic(&self) -> Monotonic {
            self.lock().monotonic
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn start() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 2, 28, 6, 59, 30).unwrap()
    }

    #[test]
    fn fake_clock_stands_still_until_advanced() {
        let clock = FakeClock::new(start());
        assert_eq!(clock.now_utc(), start());
        assert_eq!(clock.now_utc(), start());
        assert_eq!(clock.now_monotonic(), Monotonic(Duration::ZERO));
    }

    #[test]
    fn fake_clock_advance_moves_both_readings() {
        let clock = FakeClock::new(start());
        clock.advance(Duration::from_secs(45));
        assert_eq!(
            clock.now_utc(),
            Utc.with_ymd_and_hms(2026, 2, 28, 7, 0, 15).unwrap()
        );
        assert_eq!(clock.now_monotonic(), Monotonic(Duration::from_secs(45)));
    }

    #[test]
    fn fake_clock_clones_and_shared_handles_share_time() {
        let clock = FakeClock::new(start());
        let shared: SharedClock = clock.shared();
        let other = clock.clone();
        other.advance(Duration::from_secs(60));
        assert_eq!(shared.now_utc(), clock.now_utc());
        assert_eq!(shared.now_monotonic(), clock.now_monotonic());
        assert_eq!(
            shared.now_monotonic().elapsed_since_origin(),
            Duration::from_secs(60)
        );
    }

    #[test]
    fn wall_clock_jump_does_not_move_monotonic_reading() {
        let clock = FakeClock::new(start());
        let before = clock.now_monotonic();
        clock.set_utc(Utc.with_ymd_and_hms(2025, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(clock.now_monotonic(), before);
        clock.set_utc(Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(clock.now_monotonic(), before);
        assert_eq!(
            clock.now_utc(),
            Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap()
        );
    }

    #[test]
    fn fake_clock_advance_saturates_instead_of_panicking() {
        let clock = FakeClock::new(start());
        clock.advance(Duration::MAX);
        assert_eq!(clock.now_utc(), DateTime::<Utc>::MAX_UTC);
        assert_eq!(clock.now_monotonic(), Monotonic(Duration::MAX));
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.now_utc(), DateTime::<Utc>::MAX_UTC);
    }

    #[test]
    fn ttl_expiry_is_measured_on_monotonic_reading() {
        let clock = FakeClock::new(start());
        let stored = clock.now_monotonic();
        let ttl = Duration::from_secs(120);
        clock.advance(Duration::from_secs(119));
        assert!(!stored.is_expired(ttl, clock.now_monotonic()));
        // A wall-clock jump forward must not expire the entry.
        clock.set_utc(Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
        assert!(!stored.is_expired(ttl, clock.now_monotonic()));
        clock.advance(Duration::from_secs(1));
        assert!(stored.is_expired(ttl, clock.now_monotonic()));
    }

    #[test]
    fn monotonic_arithmetic_saturates() {
        let early = Monotonic(Duration::from_secs(10));
        let late = Monotonic(Duration::from_secs(25));
        assert_eq!(late.saturating_since(early), Duration::from_secs(15));
        assert_eq!(early.saturating_since(late), Duration::ZERO);
        assert!(early.is_expired(Duration::ZERO, early));
    }

    #[test]
    fn system_clock_monotonic_never_decreases() {
        let clock = SystemClock::new();
        let first = clock.now_monotonic();
        let second = clock.now_monotonic();
        assert!(second >= first);
        let shared = SystemClock::shared();
        let wall = shared.now_utc();
        assert!(wall.timestamp() > 0);
    }
}
