//! Dependency-free full-jitter exponential backoff for reconnect loops.
//!
//! On each failed attempt the delay is a uniform random value in
//! `[0, min(cap, base * 2^attempt)]`. The cap bounds the wait under sustained
//! failure; the jitter decorrelates many clients that lost the same server at
//! once, so they do not all reconnect on the same tick and re-storm it (a
//! "reconnect storm" / thundering herd). Reset the attempt counter via
//! [`FullJitterBackoff::reset`] once a connection succeeds.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Attempts are clamped to this before shifting, so `base << attempt` never overflows.
const MAX_SHIFT: u32 = 20;

pub(crate) struct FullJitterBackoff {
    base_ms: u64,
    cap_ms: u64,
    attempt: u32,
    // xorshift64 state; seeded per-instance from the wall clock so independent
    // processes draw independent delays (which is what decorrelates them).
    state: u64,
}

impl FullJitterBackoff {
    pub(crate) fn new(base: Duration, cap: Duration) -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            | 1; // xorshift64 must not be seeded with zero
        Self {
            base_ms: base.as_millis() as u64,
            cap_ms: cap.as_millis() as u64,
            attempt: 0,
            state: seed,
        }
    }

    /// Clear the attempt counter after a successful connection, so the next loss starts from `base`.
    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }

    /// The next backoff delay, advancing the attempt counter.
    pub(crate) fn next_delay(&mut self) -> Duration {
        let window = self
            .base_ms
            .saturating_mul(1u64 << self.attempt.min(MAX_SHIFT))
            .min(self.cap_ms);
        self.attempt = self.attempt.saturating_add(1);
        if window == 0 {
            return Duration::ZERO;
        }
        Duration::from_millis(self.next_u64() % (window + 1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_delay_is_within_base_window() {
        // A fresh backoff (attempt 0) draws from [0, base], since base < cap here.
        for _ in 0..100 {
            let mut b = FullJitterBackoff::new(Duration::from_millis(500), Duration::from_secs(30));
            assert!(b.next_delay() <= Duration::from_millis(500));
        }
    }

    #[test]
    fn delay_never_exceeds_cap() {
        let mut b = FullJitterBackoff::new(Duration::from_millis(250), Duration::from_secs(5));
        for _ in 0..500 {
            assert!(b.next_delay() <= Duration::from_secs(5));
        }
    }

    #[test]
    fn reset_returns_to_base_window() {
        let mut b = FullJitterBackoff::new(Duration::from_millis(500), Duration::from_secs(30));
        for _ in 0..10 {
            b.next_delay(); // escalate the attempt counter well past the base window
        }
        b.reset();
        assert!(b.next_delay() <= Duration::from_millis(500));
    }
}
