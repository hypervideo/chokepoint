use crate::time::Instant;
use std::{
    collections::VecDeque,
    time::Duration,
};

/// Maximum timer-jitter catch-up allowed while backlogged in [`SteadyBandwidthLimiter`], so high
/// bitrates still match their configured rate under coarse timers (such as browser `setTimeout`),
/// without allowing large bursts after idle periods or event-loop stalls.
const MAX_BACKLOG_CATCHUP: Duration = Duration::from_millis(10);

/// Bottleneck queue delay threshold above which [`SteadyBandwidthLimiter::is_overflow_at`] reports
/// overflow. Paced bursts within this buffer are absorbed without spurious overflow loss; sustained
/// rates above the configured link rate exceed it and become subject to `drop_ratio`.
pub const STEADY_OVERFLOW_THRESHOLD: Duration = Duration::from_millis(100);

/// Legacy sliding-window bandwidth limiter.
///
/// Allows up to `limit` bytes within each `window` (1 second in bursty mode), then blocks until
/// earlier entries age out of the window.
#[derive(Debug, Default)]
pub struct BandwidthLimiter {
    limit: usize,
    current_burden: usize,
    requests: VecDeque<(Instant, usize)>,
    window: Duration,
}

impl BandwidthLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            ..Default::default()
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn limit_reached(&self) -> bool {
        self.capacity_left() == 0
    }

    pub fn capacity_left(&self) -> usize {
        self.limit.saturating_sub(self.current_burden)
    }

    /// The earliest instant at which expiring queued window entries brings the burden below
    /// `self.limit`, or `None` if the window is empty.
    pub fn deadline(&self) -> Option<Instant> {
        if !self.limit_reached() {
            return self.requests.front().map(|(time, _)| *time + self.window);
        }
        let mut remaining = self.current_burden;
        for (time, weight) in &self.requests {
            remaining = remaining.saturating_sub(*weight);
            if remaining < self.limit {
                return Some(*time + self.window);
            }
        }
        self.requests.back().map(|(time, _)| *time + self.window)
    }

    pub fn deadline_duration(&self, now: Instant) -> Option<Duration> {
        self.deadline()
            .and_then(|deadline| deadline.checked_duration_since(now))
    }

    pub fn update_at(&mut self, now: Instant) {
        let Some(cutoff) = now.checked_sub(self.window) else {
            return;
        };
        let n = self.requests.iter().take_while(|(time, _)| *time <= cutoff).count();
        if n == 0 {
            return;
        };
        let remaining = self.requests.split_off(n);
        for (_, weight) in self.requests.drain(..) {
            self.current_burden = self.current_burden.saturating_sub(weight);
        }
        self.requests = remaining;
    }

    pub fn add_request(&mut self, weight: usize) {
        self.add_request_at(weight, Instant::now())
    }

    pub fn add_request_at(&mut self, weight: usize, now: Instant) {
        self.requests.push_back((now, weight));
        self.current_burden = self.current_burden.saturating_add(weight);
        self.update_at(now);
    }
}

/// Wire-rate packet serialization / leaky-bucket bandwidth limiter.
///
/// Sending a packet of `N` bytes at `B` bytes/sec advances the link's `next_free` timestamp by
/// `N / B` seconds, spacing packets evenly at the configured rate instead of emitting 1-second
/// bursts.
#[derive(Debug, Clone)]
pub struct SteadyBandwidthLimiter {
    bytes_per_second: usize,
    next_free: Option<Instant>,
    backlogged: bool,
}

impl SteadyBandwidthLimiter {
    pub fn new(bytes_per_second: usize) -> Self {
        Self {
            bytes_per_second,
            next_free: None,
            backlogged: false,
        }
    }

    pub fn bytes_per_second(&self) -> usize {
        self.bytes_per_second
    }

    /// Time required to serialize `bytes` onto the link at `bytes_per_second`.
    pub fn serialization_duration(&self, bytes: usize) -> Duration {
        if bytes == 0 || self.bytes_per_second == 0 {
            return Duration::ZERO;
        }
        let bps = self.bytes_per_second;
        let secs = (bytes / bps) as u64;
        let rem = (bytes % bps) as u128;
        let nanos = ((rem * 1_000_000_000) / bps as u128) as u32;
        Duration::new(secs, nanos)
    }

    pub fn is_limited_at(&self, now: Instant) -> bool {
        self.next_free.is_some_and(|next_free| next_free > now)
    }

    /// Whether the link's remaining serialization time plus `queued_bytes` waiting for the link
    /// exceeds [`STEADY_OVERFLOW_THRESHOLD`].
    pub fn is_overflow_at(&self, now: Instant, queued_bytes: usize) -> bool {
        let remaining = self.deadline_duration(now).unwrap_or(Duration::ZERO);
        remaining.saturating_add(self.serialization_duration(queued_bytes)) > STEADY_OVERFLOW_THRESHOLD
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.next_free
    }

    pub fn deadline_duration(&self, now: Instant) -> Option<Duration> {
        self.next_free
            .and_then(|next_free| next_free.checked_duration_since(now))
    }

    pub fn mark_backlogged(&mut self) {
        self.backlogged = true;
    }

    pub fn clear_backlog(&mut self) {
        self.backlogged = false;
    }

    pub fn add_request(&mut self, bytes: usize) {
        self.add_request_at(bytes, Instant::now());
    }

    pub fn add_request_at(&mut self, bytes: usize, now: Instant) {
        let duration = self.serialization_duration(bytes);
        let base = match self.next_free {
            Some(next_free) if next_free >= now => next_free,
            Some(next_free) if self.backlogged => {
                let floor = now.checked_sub(MAX_BACKLOG_CATCHUP).unwrap_or(now);
                next_free.max(floor)
            }
            _ => now,
        };
        self.next_free = Some(base + duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_based_capacity_window() {
        let mut limiter = BandwidthLimiter::new(10, Duration::from_secs(1));
        assert_eq!(limiter.capacity_left(), 10);

        let t0 = Instant::now();
        limiter.add_request_at(5, t0);
        assert_eq!(limiter.capacity_left(), 5);

        let t1 = t0 + Duration::from_millis(500);
        limiter.add_request_at(5, t1);
        assert_eq!(limiter.capacity_left(), 0);
        limiter.add_request_at(1, t1); // We allow to still add more requests

        // Burden is 11: expiring (t0, 5) leaves 6 (< 10), so deadline is t0 + 1s.
        let t2 = t1 + Duration::from_millis(400);
        let duration = limiter.deadline_duration(t2).unwrap();
        assert_eq!(duration, Duration::from_millis(100));

        // At exact deadline t0 + 1s, (t0, 5) expires leaving burden 6 -> capacity 4.
        let t3 = t0 + Duration::from_secs(1);
        limiter.update_at(t3);
        assert_eq!(limiter.capacity_left(), 4);
    }

    #[test]
    fn window_deadline_accounts_for_overshoot() {
        let mut limiter = BandwidthLimiter::new(10, Duration::from_secs(1));
        let t0 = Instant::now();
        limiter.add_request_at(4, t0);
        let t1 = t0 + Duration::from_millis(200);
        limiter.add_request_at(11, t1);

        // Expiring (t0, 4) still leaves burden 11 >= 10, so capacity only frees at t1 + 1s.
        assert_eq!(limiter.deadline(), Some(t1 + Duration::from_secs(1)));
    }

    #[test]
    fn steady_limiter_paces_at_exact_wire_rate() {
        // 100 kbit/s = 12,500 B/s => 1,250 B takes exactly 100ms.
        let mut limiter = SteadyBandwidthLimiter::new(12_500);
        assert_eq!(limiter.serialization_duration(1_250), Duration::from_millis(100));
        assert_eq!(limiter.serialization_duration(1_200), Duration::from_millis(96));
        assert_eq!(limiter.serialization_duration(0), Duration::ZERO);

        let t0 = Instant::now();
        assert!(!limiter.is_limited_at(t0));
        limiter.add_request_at(1_250, t0);
        assert!(limiter.is_limited_at(t0));
        assert_eq!(limiter.deadline(), Some(t0 + Duration::from_millis(100)));
        assert_eq!(
            limiter.deadline_duration(t0 + Duration::from_millis(40)),
            Some(Duration::from_millis(60))
        );

        // Still limited at 99ms, free at exact 100ms.
        assert!(limiter.is_limited_at(t0 + Duration::from_millis(99)));
        assert!(!limiter.is_limited_at(t0 + Duration::from_millis(100)));

        // Next packet at exact 100ms advances next_free to 200ms.
        limiter.add_request_at(1_250, t0 + Duration::from_millis(100));
        assert_eq!(limiter.deadline(), Some(t0 + Duration::from_millis(200)));
    }

    #[test]
    fn steady_limiter_overflow_allows_small_bursts_and_flags_excess_backlog() {
        // 100,000 B/s => 1,000 B takes 10ms; 100ms threshold holds 10,000 B.
        let mut limiter = SteadyBandwidthLimiter::new(100_000);
        let t0 = Instant::now();
        limiter.add_request_at(1_000, t0); // 10ms remaining

        // 9,000 B queued (90ms) + 10ms remaining == 100ms -> not overflow yet.
        assert!(!limiter.is_overflow_at(t0, 9_000));
        // 9,100 B queued (91ms) + 10ms remaining == 101ms -> overflow.
        assert!(limiter.is_overflow_at(t0, 9_100));
    }

    #[test]
    fn steady_limiter_does_not_accumulate_idle_burst_credit() {
        let mut limiter = SteadyBandwidthLimiter::new(12_500);
        let t0 = Instant::now();
        limiter.add_request_at(100, t0); // 8ms
        limiter.clear_backlog();

        // Idle for 5 seconds, then send two 100B packets back-to-back.
        let t1 = t0 + Duration::from_secs(5);
        assert!(!limiter.is_limited_at(t1));
        limiter.add_request_at(100, t1);
        // Second packet must wait 8ms; no idle burst credit allowed.
        assert!(limiter.is_limited_at(t1));
        assert_eq!(limiter.deadline(), Some(t1 + Duration::from_millis(8)));
    }

    #[test]
    fn steady_limiter_absorbs_small_timer_jitter_while_backlogged_but_caps_stalls() {
        // 5 Mbit/s = 625,000 B/s => 1,250 B takes 2ms.
        let mut limiter = SteadyBandwidthLimiter::new(625_000);
        let t0 = Instant::now();
        limiter.add_request_at(1_250, t0); // next_free = t0 + 2ms
        limiter.mark_backlogged();

        // Timer wakes 2ms late (at t0 + 4ms, typical browser 4ms clamp).
        let t_late = t0 + Duration::from_millis(4);
        limiter.add_request_at(1_250, t_late); // base = t0 + 2ms -> next_free = t0 + 4ms
        assert!(!limiter.is_limited_at(t_late));
        limiter.add_request_at(1_250, t_late); // base = t0 + 4ms -> next_free = t0 + 6ms
        assert!(limiter.is_limited_at(t_late));
        assert_eq!(limiter.deadline(), Some(t0 + Duration::from_millis(6)));

        // After a long 500ms event-loop stall, catch-up is capped at MAX_BACKLOG_CATCHUP (10ms).
        let t_stall = t0 + Duration::from_millis(500);
        limiter.add_request_at(1_250, t_stall);
        assert_eq!(
            limiter.deadline(),
            Some(t_stall - MAX_BACKLOG_CATCHUP + Duration::from_millis(2))
        );
    }
}
