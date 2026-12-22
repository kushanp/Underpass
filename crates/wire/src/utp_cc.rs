//! Delay-based congestion control and RTT estimation for µTP (BEP 29,
//! "congestion control" and "timeouts").
//!
//! This is the part that distinguishes µTP from TCP. TCP treats packet loss as
//! the congestion signal; µTP treats **buffering delay** as it. Every packet
//! carries a high-resolution timestamp, the receiver feeds back the difference
//! against its own clock, and the sender keeps a sliding minimum of the lowest
//! value seen. The gap between that minimum and the current sample is how much
//! the link is buffering, and the window moves to hold the gap at the target.
//!
//! The consequence is the reason µTP exists: when a modem's send queue starts to
//! fill because something else is using the line, the delay rises and µTP backs
//! off without any packet being lost. An interactive TCP flow on the same link
//! then finds room. A conventional rate cap cannot do this, which is the whole
//! argument in BEP 29's rationale section.
//!
//! Three pieces of state drive it:
//!
//! - [`Congestion`] — the delay-based window, which is what sends.
//! - [`Rtt`] — a smoothed round-trip time and variance, which sets the timeout
//!   and tells the congestion controller how much a round trip is worth.
//! - [`Timeout`] — when the connection has heard nothing and must retransmit.

use std::time::{Duration, Instant};

use crate::utp::{
    BASE_DELAY_WINDOW, INITIAL_TIMEOUT_MS, INITIAL_WINDOW, MAX_CWND_INCREASE_PACKETS_PER_RTT,
    MAX_TIMEOUT_MULTIPLIER, MAX_WINDOW, MIN_TIMEOUT_MS, TARGET_DELAY_US,
};

/// The delay-based window (BEP 29, "congestion control").
///
/// `max_window` is the number of packets that may be in flight; a packet may be
/// sent only when `in_flight + 1 <= max_window`, and also only when the peer's
/// advertised window allows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Congestion {
    /// Packets that may be in flight. This is the value the controller moves.
    max_window: f64,
    /// The smallest delay seen recently, which is the link's baseline.
    base_delay_us: u32,
    /// When `base_delay_us` was set, so it can age out of the sliding window.
    base_delay_at: Option<Instant>,
}

impl Default for Congestion {
    fn default() -> Self {
        Self {
            max_window: INITIAL_WINDOW as f64,
            base_delay_us: 0,
            base_delay_at: None,
        }
    }
}

impl Congestion {
    /// The window in packets, truncated to a whole number.
    ///
    /// A fractional window is what makes the controller converge smoothly, so
    /// the rounding happens here at the point of use rather than in the
    /// arithmetic.
    pub fn max_window(&self) -> usize {
        self.max_window.floor().max(1.0) as usize
    }

    /// The current window, unrounded, for tests and diagnostics.
    pub fn max_window_exact(&self) -> f64 {
        self.max_window
    }

    /// The link's baseline delay, the sliding minimum over the last two minutes.
    pub fn base_delay_us(&self) -> u32 {
        self.base_delay_us
    }

    /// The baseline as of `now`, after ageing. Exposed so a caller can check
    /// whether the baseline is still live without disturbing it.
    pub fn base_delay_us_at(&mut self, now: Instant) -> u32 {
        self.age_base_delay(now);
        self.base_delay_us
    }

    /// How much the link is buffering right now, in microseconds.
    ///
    /// This is `timestamp_diff_us` minus the baseline. Before any sample has
    /// arrived there is no measurement, which is reported as zero rather than as
    /// a spurious value.
    pub fn our_delay_us(&self, timestamp_diff_us: u32, _now: Instant) -> u32 {
        if self.base_delay_at.is_none() {
            // The first packet has no baseline yet; its own sample becomes it.
            return 0;
        }
        timestamp_diff_us.saturating_sub(self.base_delay_us)
    }

    /// Fold a delay sample into the baseline and move the window.
    ///
    /// This is the whole of BEP 29's congestion control: the sliding minimum
    /// becomes the new baseline if this sample is lower, and the window is scaled
    /// by how far the current delay sits from the target.
    pub fn on_delay_sample(&mut self, timestamp_diff_us: u32, in_flight: usize, now: Instant) {
        self.age_base_delay(now);

        if self.base_delay_at.is_none() || timestamp_diff_us < self.base_delay_us {
            self.base_delay_us = timestamp_diff_us;
            self.base_delay_at = Some(now);
        }

        // `off_target` is how far the measured delay sits above the target. A
        // negative value means the link is running faster than the target delay,
        // which is the case that should grow the window.
        let our_delay = self.our_delay_us(timestamp_diff_us, now) as f64;
        let off_target = TARGET_DELAY_US as f64 - our_delay;

        // BEP 29's formula: scale the error to units of target delays, scale by
        // how full the window already is, then move the window by that much.
        let delay_factor = off_target / TARGET_DELAY_US as f64;
        let window_factor = in_flight as f64 / self.max_window.max(1.0);
        let scaled_gain =
            MAX_CWND_INCREASE_PACKETS_PER_RTT * delay_factor * window_factor;
        self.max_window += scaled_gain;

        // A window below zero means the link is saturated, and BEP 29 says clamp
        // it there; the timeout path then forces it back to one packet so the
        // connection can probe again.
        if self.max_window < 0.0 {
            self.max_window = 0.0;
        }
        if self.max_window > MAX_WINDOW as f64 {
            self.max_window = MAX_WINDOW as f64;
        }
    }

    /// Halve the window, for a packet loss (BEP 29, "packet loss").
    ///
    /// This mimics TCP's multiplicative decrease. It is applied on loss rather
    /// than on delay, which is the one place µTP still treats loss as a signal.
    pub fn on_loss(&mut self) {
        self.max_window = (self.max_window * 0.5).max(1.0);
    }

    /// Force the window down to one packet, for a timeout.
    ///
    /// BEP 29, "timeouts": a timed-out socket shrinks its packet size and window
    /// to the smallest so it can send exactly one packet, which is how a socket
    /// whose window reached zero gets going again.
    pub fn on_timeout(&mut self) {
        self.max_window = 1.0;
    }

    /// Age the baseline out of its two-minute window.
    ///
    /// Without this the baseline would be the delay from hours ago, and a link
    /// that has genuinely become slower would never register as buffering.
    fn age_base_delay(&mut self, now: Instant) {
        if let Some(at) = self.base_delay_at {
            if now.saturating_duration_since(at) > BASE_DELAY_WINDOW {
                self.base_delay_us = 0;
                self.base_delay_at = None;
            }
        }
    }
}

/// A smoothed round-trip time (BEP 29, "timeouts").
///
/// Only packets sent exactly once contribute, because with a retransmit it is
/// no longer clear which transmission the ack measures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rtt {
    /// The smoothed round trip.
    pub rtt: Duration,
    /// The smoothed variance, which sets how much slack the timeout gets.
    pub variance: Duration,
    /// True once a sample has been taken.
    pub sampled: bool,
}

impl Default for Rtt {
    fn default() -> Self {
        Self {
            rtt: Duration::from_millis(INITIAL_TIMEOUT_MS),
            variance: Duration::from_millis(INITIAL_TIMEOUT_MS / 2),
            sampled: false,
        }
    }
}

impl Rtt {
    /// Fold one round-trip sample in, using BEP 29's formulas:
    ///
    /// ```text
    /// delta = rtt - sample
    /// rtt_var += (abs(delta) - rtt_var) / 4
    /// rtt      += (sample - rtt) / 8
    /// ```
    ///
    /// The asymmetry is deliberate: the variance is an exponential moving
    /// average with weight 1/4 and the mean one with weight 1/8, so a delay
    /// spike widens the timeout quickly while the mean does not swing with every
    /// sample.
    pub fn sample(&mut self, sample: Duration) {
        if !self.sampled {
            // The first sample is taken as-is; smoothing toward it would only
            // delay convergence by several round trips.
            self.rtt = sample;
            self.variance = sample / 2;
            self.sampled = true;
            return;
        }
        // `delta` is the gap between the sample and the current mean, so the
        // direction of the move is preserved by comparing the two.
        let magnitude = signed_diff(sample, self.rtt);

        // The variance moves a quarter of the way toward the magnitude.
        self.variance = move_toward(self.variance, magnitude, 4);
        // The mean moves an eighth of the way toward the sample.
        self.rtt = move_toward(self.rtt, sample, 8);

        // A zero variance would collapse the timeout to the round trip alone, so
        // it is floored at a millisecond.
        if self.variance.is_zero() {
            self.variance = Duration::from_millis(1);
        }
    }

    /// The packet timeout derived from the current estimate.
    ///
    /// BEP 29: `max(rtt + rtt_var * 4, 500)` milliseconds. The floor is what
    /// keeps a fast link from timing out on ordinary jitter.
    pub fn timeout(&self) -> Duration {
        let slack = self.variance.saturating_mul(4);
        let candidate = self.rtt.saturating_add(slack);
        candidate.max(Duration::from_millis(MIN_TIMEOUT_MS))
    }
}

/// When a connection has heard nothing and must act (BEP 29, "timeouts").
#[derive(Debug, Clone, Copy)]
pub struct Timeout {
    /// The current timeout, doubled for each consecutive expiry.
    pub current: Duration,
    /// Consecutive expiries, which reset once a packet arrives.
    pub consecutive: u32,
}

impl Default for Timeout {
    fn default() -> Self {
        Self {
            current: Duration::from_millis(INITIAL_TIMEOUT_MS),
            consecutive: 0,
        }
    }
}

impl Timeout {
    /// Reset after any packet arrives, and re-derive the timeout from `rtt`.
    pub fn on_packet_received(&mut self, rtt: &Rtt) {
        self.consecutive = 0;
        self.current = rtt.timeout();
    }

    /// Record an expiry: double the timeout and count it.
    ///
    /// BEP 29 doubles for every consecutive timeout, so a dead peer is given up
    /// on geometrically rather than hanging indefinitely.
    pub fn on_expired(&mut self) {
        self.consecutive = self.consecutive.saturating_add(1);
        self.current = self.current.saturating_mul(2);
    }

    /// Whether the connection should be abandoned (BEP 29's own bound).
    pub fn is_dead(&self) -> bool {
        self.consecutive >= MAX_TIMEOUT_MULTIPLIER as u32
    }
}

/// The absolute difference between two durations.
fn signed_diff(a: Duration, b: Duration) -> Duration {
    a.abs_diff(b)
}

/// Move `current` toward `target` by `1 / divisor` of the gap.
///
/// This is the exponential-moving-average step both of BEP 29's formulas use.
/// The divisor is 4 for the variance and 8 for the mean.
fn move_toward(current: Duration, target: Duration, divisor: u32) -> Duration {
    if current == target {
        return current;
    }
    let divisor = divisor.max(1);
    let gap = current.abs_diff(target);
    // Ceiling division on the nanosecond count, so the step is at least one
    // nanosecond and the mean can never stall on a sub-microsecond gap.
    let step = Duration::from_nanos(
        gap.as_nanos().div_ceil(divisor as u128).min(u64::MAX as u128) as u64,
    );
    if target >= current {
        current.saturating_add(step).min(target)
    } else {
        current.saturating_sub(step).max(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    #[test]
    fn the_first_sample_becomes_the_baseline() {
        // With one sample there is nothing to compare against, so the baseline
        // is that sample and the measured delay is zero.
        let mut cc = Congestion::default();
        let now = Instant::now();
        cc.on_delay_sample(50_000, 1, now);
        assert_eq!(cc.base_delay_us(), 50_000);
        assert_eq!(cc.our_delay_us(50_000, now), 0, "no buffering yet");
    }

    #[test]
    fn the_baseline_only_moves_downwards() {
        // It is a sliding *minimum*, so a later higher sample must not raise it.
        let mut cc = Congestion::default();
        let now = Instant::now();
        cc.on_delay_sample(50_000, 1, now);
        cc.on_delay_sample(90_000, 1, now);
        assert_eq!(cc.base_delay_us(), 50_000, "the minimum is kept");
        cc.on_delay_sample(20_000, 1, now);
        assert_eq!(cc.base_delay_us(), 20_000, "a lower sample moves it");
    }

    #[test]
    fn buffering_delay_is_the_gap_above_the_baseline() {
        let mut cc = Congestion::default();
        let now = Instant::now();
        cc.on_delay_sample(40_000, 1, now);
        assert_eq!(cc.our_delay_us(140_000, now), 100_000, "100 ms buffered");
        // A sample below the baseline cannot report negative delay.
        assert_eq!(cc.our_delay_us(10_000, now), 0, "saturates at zero");
    }

    #[test]
    fn a_fast_link_grows_the_window() {
        // Delay at or below the target means the link is not buffering, so the
        // window should open up.
        let mut cc = Congestion::default();
        let now = Instant::now();
        cc.on_delay_sample(10_000, 4, now);
        let before = cc.max_window_exact();
        for _ in 0..10 {
            cc.on_delay_sample(10_000, 4, now);
        }
        assert!(
            cc.max_window_exact() > before,
            "the window grows: {before} -> {}",
            cc.max_window_exact()
        );
    }

    #[test]
    fn a_buffered_link_shrinks_the_window() {
        // This is the behaviour µTP exists for: as the modem queue fills, the
        // window closes without any packet being lost.
        let mut cc = Congestion::default();
        let now = Instant::now();
        // Establish a low baseline.
        for _ in 0..20 {
            cc.on_delay_sample(10_000, 4, now);
        }
        let wide = cc.max_window_exact();
        // Now the link buffers heavily.
        for _ in 0..40 {
            cc.on_delay_sample(400_000, cc.max_window(), now);
        }
        assert!(
            cc.max_window_exact() < wide,
            "the window closes under load: {wide} -> {}",
            cc.max_window_exact()
        );
    }

    #[test]
    fn the_window_never_exceeds_its_ceiling() {
        // A long idle link must not grow the window without bound.
        let mut cc = Congestion::default();
        let now = Instant::now();
        for _ in 0..100_000 {
            cc.on_delay_sample(0, cc.max_window(), now);
        }
        assert!(cc.max_window_exact() <= MAX_WINDOW as f64, "capped");
        assert!(cc.max_window() >= 1, "but never zero, so a packet can go");
    }

    #[test]
    fn the_window_clamps_at_zero_when_saturated() {
        let mut cc = Congestion::default();
        let now = Instant::now();
        for _ in 0..5 {
            cc.on_delay_sample(1_000_000, 100, now);
        }
        assert!(cc.max_window_exact() >= 0.0, "never negative");
    }

    #[test]
    fn loss_halves_the_window() {
        // BEP 29 multiplies by 0.5 to mimic TCP, with a floor of one packet.
        let mut cc = Congestion::default();
        let now = Instant::now();
        for _ in 0..50 {
            cc.on_delay_sample(0, 4, now);
        }
        let before = cc.max_window_exact();
        cc.on_loss();
        assert_eq!(cc.max_window_exact(), (before * 0.5).max(1.0));
        // And it never drops below a single packet.
        for _ in 0..40 {
            cc.on_loss();
        }
        assert_eq!(cc.max_window(), 1, "a packet can always be sent");
    }

    #[test]
    fn a_timeout_resets_the_window_to_one_packet() {
        // BEP 29: a timed-out socket sends exactly one packet to get going again.
        let mut cc = Congestion::default();
        let now = Instant::now();
        for _ in 0..50 {
            cc.on_delay_sample(0, 4, now);
        }
        cc.on_timeout();
        assert_eq!(cc.max_window(), 1);
    }

    #[test]
    fn the_baseline_ages_out_of_its_window() {
        // Without this, a link that genuinely became slower would never register.
        let mut cc = Congestion::default();
        let start = Instant::now();
        cc.on_delay_sample(50_000, 1, start);
        assert_eq!(cc.base_delay_us(), 50_000);
        // Beyond the two-minute window the baseline is forgotten.
        let later = at(BASE_DELAY_WINDOW.as_secs() + 10);
        assert_eq!(cc.base_delay_us_at(later), 0, "the baseline aged out");
    }

    #[test]
    fn the_first_rtt_sample_is_taken_as_is() {
        let mut rtt = Rtt::default();
        assert!(!rtt.sampled);
        rtt.sample(Duration::from_millis(200));
        assert_eq!(rtt.rtt, Duration::from_millis(200));
        assert_eq!(rtt.variance, Duration::from_millis(100));
        assert!(rtt.sampled);
    }

    #[test]
    fn rtt_converges_toward_its_samples() {
        let mut rtt = Rtt::default();
        rtt.sample(Duration::from_millis(100));
        for _ in 0..50 {
            rtt.sample(Duration::from_millis(200));
        }
        // The mean moves an eighth of the way each time, so it approaches 200
        // without reaching it in a few dozen rounds.
        assert!(
            rtt.rtt > Duration::from_millis(150) && rtt.rtt < Duration::from_millis(200),
            "the mean settles below the sample: {:?}",
            rtt.rtt
        );
    }

    #[test]
    fn the_variance_reacts_faster_than_the_mean() {
        // This is what makes a delay spike raise the timeout promptly.
        let mut rtt = Rtt::default();
        for _ in 0..10 {
            rtt.sample(Duration::from_millis(100));
        }
        let before_var = rtt.variance;
        let before_rtt = rtt.rtt;
        rtt.sample(Duration::from_millis(200));
        assert!(
            rtt.variance > before_var,
            "the variance rises on a spike: {before_var:?} -> {:?}",
            rtt.variance
        );
        assert!(
            rtt.rtt > before_rtt && rtt.rtt < before_rtt + Duration::from_millis(100),
            "the mean moves more slowly"
        );
    }

    #[test]
    fn the_timeout_has_a_half_second_floor() {
        // BEP 29: `max(rtt + rtt_var * 4, 500)` ms.
        let mut rtt = Rtt::default();
        rtt.sample(Duration::from_millis(10));
        rtt.sample(Duration::from_millis(10));
        assert!(rtt.timeout() >= Duration::from_millis(500), "the floor holds");
        assert_eq!(rtt.timeout(), Duration::from_millis(500), "and it is exact here");
    }

    #[test]
    fn the_timeout_scales_with_the_variance() {
        let mut steady = Rtt::default();
        for _ in 0..40 {
            steady.sample(Duration::from_millis(100));
        }
        let mut jittery = Rtt::default();
        jittery.sample(Duration::from_millis(100));
        for i in 0..40 {
            // Alternate widely to keep the variance high.
            jittery.sample(Duration::from_millis(if i % 2 == 0 { 400 } else { 10 }));
        }
        assert!(
            jittery.timeout() > steady.timeout(),
            "a noisier link gets a longer timeout: {:?} vs {:?}",
            jittery.timeout(),
            steady.timeout()
        );
    }

    #[test]
    fn a_timeout_doubles_until_the_connection_is_given_up_on() {
        let mut t = Timeout::default();
        assert_eq!(t.current, Duration::from_millis(INITIAL_TIMEOUT_MS));
        t.on_expired();
        assert_eq!(t.current, Duration::from_millis(2000));
        t.on_expired();
        assert_eq!(t.current, Duration::from_millis(4000));
        assert!(!t.is_dead(), "two expiries is not yet fatal");
        for _ in 0..MAX_TIMEOUT_MULTIPLIER as u32 {
            t.on_expired();
        }
        assert!(t.is_dead(), "the connection is abandoned");
    }

    #[test]
    fn receiving_a_packet_resets_the_timeout_count() {
        let mut t = Timeout::default();
        t.on_expired();
        t.on_expired();
        assert_eq!(t.consecutive, 2);
        let rtt = Rtt::default();
        t.on_packet_received(&rtt);
        assert_eq!(t.consecutive, 0, "the peer is alive again");
        assert_eq!(t.current, rtt.timeout());
    }

    #[test]
    fn a_fresh_timeout_is_one_second() {
        // BEP 29 sets the initial timeout at 1000 ms.
        assert_eq!(Timeout::default().current, Duration::from_millis(1000));
    }
}