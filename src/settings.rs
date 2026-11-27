use crate::{
    bandwidth_limiter::{
        BandwidthLimiter,
        SteadyBandwidthLimiter,
    },
    time::Instant,
};
use std::time::Duration;
use tokio::sync::mpsc;

/// Settings for the [`crate::ChokeStream`] and [`crate::ChokeSink`].
// Uses double options to allow for partial updates. See `ChokeStream::apply_settings`.
#[derive(Default)]
#[allow(clippy::type_complexity)]
pub struct ChokeSettings {
    pub(crate) settings_rx: Option<mpsc::Receiver<ChokeSettings>>,
    pub(crate) latency_distribution: Option<Option<Box<dyn FnMut() -> Option<Duration> + Send + Sync>>>,
    pub(crate) drop_probability: Option<f64>,
    pub(crate) corrupt_probability: Option<f64>,
    pub(crate) duplicate_probability: Option<f64>,
    pub(crate) bandwidth_limit: Option<Option<BandwidthLimit>>,
    pub(crate) ordering: Option<ChokeSettingsOrder>,
}

/// How [`ChokeSettings::set_bandwidth_limit_with_mode`] enforces the configured bandwidth limit.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum BandwidthLimitMode {
    /// Wire-rate packet serialization pacing (default).
    ///
    /// Sending a packet of `N` bytes at `B` bytes/sec advances the link's next-free time by `N / B`
    /// seconds, spacing packets evenly at the configured rate instead of emitting 1-second bursts.
    #[default]
    Steady,
    /// Legacy 1-second sliding window.
    ///
    /// Allows up to `B` bytes to leave back-to-back within a 1-second window, then blocks until
    /// earlier entries age out of the window.
    Bursty,
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChokeSettingsOrder {
    /// Consume items as fast as possible from the inner stream. If items are delayed, their order might be changed.
    Unordered,
    /// Consume items as fast as possible from the inner stream, but ensure ordering. This is done by adjusting the
    /// delay of each item and might potentially block until a delayed item is ready.
    #[default]
    Ordered,
    /// `Backpressure` works by not consuming from the inner stream until the currently queued item has been processed.
    /// Without backpressure, the [`crate::ChokeStream`] will consume items as fast as possible.
    Backpressure,
}

#[derive(Debug)]
pub(crate) enum BandwidthLimiterKind {
    Steady(SteadyBandwidthLimiter),
    Bursty(BandwidthLimiter),
}

impl BandwidthLimiterKind {
    pub(crate) fn config(&self) -> (BandwidthLimitMode, usize) {
        match self {
            Self::Steady(limiter) => (BandwidthLimitMode::Steady, limiter.bytes_per_second()),
            Self::Bursty(limiter) => (BandwidthLimitMode::Bursty, limiter.limit()),
        }
    }

    pub(crate) fn is_limited_at(&mut self, now: Instant) -> bool {
        match self {
            Self::Steady(limiter) => limiter.is_limited_at(now),
            Self::Bursty(limiter) => {
                limiter.update_at(now);
                limiter.limit_reached()
            }
        }
    }

    pub(crate) fn is_overflow_at(&mut self, now: Instant, queued_bytes: usize) -> bool {
        match self {
            Self::Steady(limiter) => limiter.is_overflow_at(now, queued_bytes),
            Self::Bursty(limiter) => {
                limiter.update_at(now);
                limiter.limit_reached()
            }
        }
    }

    pub(crate) fn add_request_at(&mut self, bytes: usize, now: Instant) {
        match self {
            Self::Steady(limiter) => limiter.add_request_at(bytes, now),
            Self::Bursty(limiter) => limiter.add_request_at(bytes, now),
        }
    }

    pub(crate) fn mark_backlogged(&mut self) {
        if let Self::Steady(limiter) = self {
            limiter.mark_backlogged();
        }
    }

    pub(crate) fn clear_backlog(&mut self) {
        if let Self::Steady(limiter) = self {
            limiter.clear_backlog();
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Steady(limiter) => limiter.deadline(),
            Self::Bursty(limiter) => limiter.deadline(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct BandwidthLimit {
    pub(crate) limiter: BandwidthLimiterKind,
    pub(crate) drop_ratio: f64,
}

impl BandwidthLimit {
    pub(crate) fn same_limiter_config(&self, other: &Self) -> bool {
        self.limiter.config() == other.limiter.config()
    }
}

impl std::fmt::Debug for ChokeSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChokeSettings")
            .field(
                "latency_distribution",
                if self.latency_distribution.is_some() {
                    &"Some"
                } else {
                    &"None"
                },
            )
            .field("drop_probability", &self.drop_probability)
            .field("corrupt_probability", &self.corrupt_probability)
            .field("duplicate_probability", &self.duplicate_probability)
            .field("bandwidth_limit", &self.bandwidth_limit)
            .field("ordering", &self.ordering)
            .finish()
    }
}

impl ChokeSettings {
    /// Produces a [`mpsc::Sender`] that can be used to live update the configuration being used by the
    /// [`crate::ChokeStream`] / [`crate::ChokeSink`] without recreating them.
    pub fn settings_updater(&mut self) -> mpsc::Sender<ChokeSettings> {
        let (settings_tx, settings_rx) = mpsc::channel(1);
        self.settings_rx = Some(settings_rx);
        settings_tx
    }

    /// Set the bandwidth limit in bytes per second using [`BandwidthLimitMode::Steady`] wire-rate pacing.
    pub fn set_bandwidth_limit(self, bytes_per_seconds: Option<usize>, drop_ratio: f64) -> Self {
        self.set_bandwidth_limit_with_mode(bytes_per_seconds, drop_ratio, BandwidthLimitMode::Steady)
    }

    /// Set the bandwidth limit in bytes per second with an explicit [`BandwidthLimitMode`].
    pub fn set_bandwidth_limit_with_mode(
        mut self,
        bytes_per_seconds: Option<usize>,
        drop_ratio: f64,
        mode: BandwidthLimitMode,
    ) -> Self {
        match bytes_per_seconds {
            Some(bytes_per_seconds) if bytes_per_seconds > 0 => {
                let limiter = match mode {
                    BandwidthLimitMode::Steady => {
                        BandwidthLimiterKind::Steady(SteadyBandwidthLimiter::new(bytes_per_seconds))
                    }
                    BandwidthLimitMode::Bursty => BandwidthLimiterKind::Bursty(BandwidthLimiter::new(
                        bytes_per_seconds,
                        Duration::from_millis(1000),
                    )),
                };
                self.bandwidth_limit = Some(Some(BandwidthLimit { limiter, drop_ratio }));
            }
            _ => {
                self.bandwidth_limit = Some(None);
            }
        }
        self
    }

    /// Set the latency distribution function. It produces an optional [`Duration`] that represents the latency to be
    /// added to the packet. If the function returns `None`, no latency will be added.
    pub fn set_latency_distribution<F>(mut self, f: Option<F>) -> Self
    where
        F: FnMut() -> Option<Duration> + Send + Sync + 'static,
    {
        if let Some(f) = f {
            self.latency_distribution = Some(Some(Box::new(f)));
        } else {
            self.latency_distribution = Some(None);
        }
        self
    }

    /// Set the probability of packet drop (0.0 to 1.0).
    pub fn set_drop_probability(mut self, probability: Option<f64>) -> Self {
        self.drop_probability = probability;
        self
    }

    /// Set the probability of packet corruption (0.0 to 1.0).
    pub fn set_corrupt_probability(mut self, probability: Option<f64>) -> Self {
        self.corrupt_probability = probability;
        self
    }

    /// Set the probability of packet duplication (0.0 to 1.0).
    pub fn set_duplicate_probability(mut self, probability: Option<f64>) -> Self {
        self.duplicate_probability = probability;
        self
    }

    /// Change the item ordering behavior. See [`ChokeSettingsOrder`] for more information.
    pub fn set_ordering(mut self, ordering: Option<ChokeSettingsOrder>) -> Self {
        self.ordering = ordering;
        self
    }
}
