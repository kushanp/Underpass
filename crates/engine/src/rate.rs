//! Speed limits: token buckets for download and upload (FR-9).
//!
//! A bucket holds an allowance of bytes that refills at the limit's rate and
//! holds at most one second's worth, so a quiet second cannot be saved up
//! into a burst. Each torrent has its own pair, and every torrent also draws
//! on one global pair shared across the session ([`SharedLimits`]): a byte
//! is spent only when both allow it.
//!
//! - **Upload:** a block is sent only when both buckets hold its size.
//! - **Download:** a request is sent only while both buckets have room, and
//!   pays for its block when it is sent. Paying at request time bounds what
//!   can be in flight, so the rate stays at the limit even with hundreds of
//!   requests out; a request that is cancelled later is not refunded, which
//!   errs on the slow side.

use std::sync::{Arc, Mutex};
use std::time::Instant;

/// One direction's allowance. `None` as the rate means no limit.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    rate: Option<u64>,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    /// A bucket for `rate` bytes per second, starting full.
    pub fn new(rate: Option<u64>) -> Self {
        let rate = rate.filter(|r| *r > 0);
        Self {
            rate,
            tokens: rate.map_or(0.0, |r| r as f64),
            last: Instant::now(),
        }
    }

    /// The limit, in bytes per second, or `None` for none.
    pub fn rate(&self) -> Option<u64> {
        self.rate
    }

    /// Change the limit. The allowance is capped to the new second's worth.
    pub fn set_rate(&mut self, rate: Option<u64>) {
        let rate = rate.filter(|r| *r > 0);
        if rate == self.rate {
            return;
        }
        self.rate = rate;
        self.tokens = match rate {
            Some(r) => self.tokens.min(r as f64),
            None => 0.0,
        };
    }

    /// Add what has accrued since the last refill.
    pub fn refill(&mut self, now: Instant) {
        if let Some(rate) = self.rate {
            let secs = now.saturating_duration_since(self.last).as_secs_f64();
            self.tokens = (self.tokens + secs * rate as f64).min(rate as f64);
        }
        self.last = now;
    }

    /// Bytes that may be spent now, or `None` when unlimited.
    pub fn available(&self) -> Option<u64> {
        self.rate.map(|_| self.tokens.max(0.0) as u64)
    }

    /// True when `bytes` may be spent now.
    ///
    /// A full bucket always allows one spend, however large: a limit below
    /// the block size would otherwise never let a block through. The debt
    /// is paid back before the next one.
    pub fn allows(&self, bytes: u64) -> bool {
        match self.rate {
            None => true,
            Some(rate) => self.tokens >= bytes as f64 || self.tokens >= rate as f64,
        }
    }

    /// Spend `bytes`. An unlimited bucket ignores it.
    pub fn spend(&mut self, bytes: u64) {
        if self.rate.is_some() {
            self.tokens -= bytes as f64;
        }
    }
}

/// A download and an upload bucket.
#[derive(Debug, Clone)]
pub struct Limits {
    pub down: TokenBucket,
    pub up: TokenBucket,
}

impl Limits {
    pub fn new(down: Option<u64>, up: Option<u64>) -> Self {
        Self {
            down: TokenBucket::new(down),
            up: TokenBucket::new(up),
        }
    }

    pub fn refill(&mut self, now: Instant) {
        self.down.refill(now);
        self.up.refill(now);
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::new(None, None)
    }
}

/// The global limits, shared by every torrent's session.
#[derive(Debug, Clone, Default)]
pub struct SharedLimits(Arc<Mutex<Limits>>);

impl SharedLimits {
    pub fn new(down: Option<u64>, up: Option<u64>) -> Self {
        Self(Arc::new(Mutex::new(Limits::new(down, up))))
    }

    /// Run `f` on the buckets. A poisoned lock still holds valid numbers.
    pub fn with<R>(&self, f: impl FnOnce(&mut Limits) -> R) -> R {
        let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    /// Change both limits; `None` means no limit.
    pub fn set(&self, down: Option<u64>, up: Option<u64>) {
        self.with(|l| {
            l.down.set_rate(down);
            l.up.set_rate(up);
        });
    }

    /// The download and upload limits in force; `None` means no limit.
    pub fn rates(&self) -> (Option<u64>, Option<u64>) {
        self.with(|l| (l.down.rate(), l.up.rate()))
    }
}

/// The smaller of two allowances, where `None` is unlimited.
pub fn min_allowance(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn an_unlimited_bucket_allows_anything() {
        let mut b = TokenBucket::new(None);
        assert!(b.allows(u64::MAX));
        b.spend(1 << 40);
        assert_eq!(b.available(), None);
        // A zero limit is read as no limit too.
        assert_eq!(TokenBucket::new(Some(0)).rate(), None);
    }

    #[test]
    fn a_bucket_refills_at_its_rate_and_holds_one_second() {
        let mut b = TokenBucket::new(Some(1000));
        let t = Instant::now();
        b.refill(t);
        b.spend(1000);
        assert_eq!(b.available(), Some(0));
        b.refill(t + Duration::from_millis(500));
        assert_eq!(b.available(), Some(500));
        // A long quiet spell is not saved up.
        b.refill(t + Duration::from_secs(10));
        assert_eq!(b.available(), Some(1000));
    }

    #[test]
    fn overspending_is_paid_back_before_more_is_allowed() {
        let mut b = TokenBucket::new(Some(1000));
        let t = Instant::now();
        b.refill(t);
        b.spend(1500);
        assert!(!b.allows(1));
        b.refill(t + Duration::from_millis(400));
        assert!(!b.allows(1), "still 100 bytes in debt");
        b.refill(t + Duration::from_millis(600));
        assert!(b.allows(100));
    }

    #[test]
    fn spending_over_time_matches_the_rate() {
        // Spend whenever allowed, in 16 KiB steps, for ten simulated seconds.
        let rate = 1_000_000;
        let mut b = TokenBucket::new(Some(rate));
        let t = Instant::now();
        b.refill(t);
        let mut spent = 0u64;
        for ms in 0..10_000u64 {
            b.refill(t + Duration::from_millis(ms));
            while b.allows(16 * 1024) {
                b.spend(16 * 1024);
                spent += 16 * 1024;
            }
        }
        // One second's burst plus ten seconds at the rate, give or take a block.
        let expected = rate * 11;
        assert!(spent.abs_diff(expected) <= 32 * 1024, "spent {spent}");
    }

    #[test]
    fn a_limit_below_one_block_still_lets_blocks_through() {
        // 4 KiB/s against 16 KiB blocks: one block every four seconds.
        let mut b = TokenBucket::new(Some(4096));
        let t = Instant::now();
        b.refill(t);
        let mut sent = 0u64;
        for ms in (0..20_000u64).step_by(100) {
            b.refill(t + Duration::from_millis(ms));
            if b.allows(16 * 1024) {
                b.spend(16 * 1024);
                sent += 16 * 1024;
            }
        }
        // Twenty seconds at 4 KiB/s is 80 KiB, so five blocks.
        assert_eq!(sent / (16 * 1024), 5, "sent {sent}");
    }

    #[test]
    fn lowering_the_limit_caps_the_allowance() {
        let mut b = TokenBucket::new(Some(1_000_000));
        b.set_rate(Some(1000));
        assert_eq!(b.available(), Some(1000));
        b.set_rate(None);
        assert!(b.allows(u64::MAX));
    }

    #[test]
    fn the_tighter_of_two_limits_wins() {
        assert_eq!(min_allowance(Some(5), Some(3)), Some(3));
        assert_eq!(min_allowance(None, Some(3)), Some(3));
        assert_eq!(min_allowance(Some(5), None), Some(5));
        assert_eq!(min_allowance(None, None), None);
    }
}
