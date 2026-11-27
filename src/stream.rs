use crate::{
    item::ChokeItem,
    settings::BandwidthLimit,
    time::{
        tokio_time::{
            interval,
            sleep_until,
            Interval,
            Sleep,
        },
        Instant,
    },
    ChokeSettings,
    ChokeSettingsOrder,
};
use futures::{
    Stream,
    StreamExt,
};
use rand::Rng;
use std::{
    collections::{
        BTreeMap,
        VecDeque,
    },
    future::Future,
    pin::Pin,
    task::{
        Context,
        Poll,
    },
    time::Duration,
};
use tokio::sync::mpsc;

const VERBOSE: bool = false;

/// A traffic shaper that can simulate various network conditions.
///
/// Example:
/// ```rust
/// # use chokepoint::{normal_distribution, ChokeStream, ChokeSettings};
/// # use bytes::Bytes;
/// # use chrono::{prelude::*, Duration};
/// # use futures::stream::StreamExt;
/// # use rand_distr::{num_traits::Float as _, Distribution as _, Normal};
/// # use tokio::sync::mpsc;
/// # use tokio_stream::wrappers::UnboundedReceiverStream;
/// #
/// # #[tokio::main]
/// # async fn main() {
/// let (tx, rx) = mpsc::unbounded_channel();
///
/// let mut traffic_shaper = ChokeStream::new(
///     Box::new(UnboundedReceiverStream::new(rx)),
///     ChokeSettings::default()
///         // Set the latency distribution in milliseconds
///         .set_latency_distribution(normal_distribution(
///             10.0,  /* mean */
///             15.0,  /* stddev */
///             100.0, /* max */
///         ))
///         // Set other parameters as needed
///         .set_drop_probability(Some(0.0))
///         .set_corrupt_probability(Some(0.0))
///         .set_bandwidth_limit(Some(1000 /* bytes per second */), 0.1 /* drop prob */),
/// );
///
/// // Spawn a task to send packets into the ChokeStream
/// tokio::spawn(async move {
///     for i in 0..10usize {
///         let mut data = Vec::new();
///         let now = Utc::now().timestamp_nanos_opt().unwrap();
///         data.extend_from_slice(&now.to_le_bytes());
///         data.extend_from_slice(&i.to_le_bytes());
///         println!("[{i}] emitting");
///         tx.send(Bytes::from(data)).unwrap();
///     }
/// });
///
/// // Consume packets from the stream
/// while let Some(packet) = traffic_shaper.next().await {
///     let now = Utc::now().timestamp_nanos_opt().unwrap();
///     let then = Duration::nanoseconds(i64::from_le_bytes(packet[0..8].try_into().unwrap()));
///     let i = usize::from_le_bytes(packet[8..16].try_into().unwrap());
///     let delta = Duration::nanoseconds(now - then.num_nanoseconds().unwrap());
///     println!("[{i}] received after {}ms", delta.num_milliseconds());
/// }
/// # }
/// ```
#[pin_project]
pub struct ChokeStream<T> {
    stream: Box<dyn Stream<Item = T> + Unpin>,
    stream_ended: bool,
    queue: Queue<T>,
    latency_distribution: Option<Box<dyn FnMut() -> Option<Duration> + Send + Sync>>,
    drop_probability: f64,
    corrupt_probability: f64,
    duplicate_probability: f64,
    bandwidth_limit: Option<BandwidthLimit>,
    timer: Option<(Instant, Pin<Box<Sleep>>)>,
    ordering: ChokeSettingsOrder,
    settings_rx: Option<mpsc::Receiver<ChokeSettings>>,
    has_dropped_item: bool,
    total_packets: usize,
    dropped_packets: usize,
    packets_per_second: usize,
    debug_timer: Interval,
}

impl<T: ChokeItem> ChokeStream<T> {
    pub fn new(stream: Box<dyn Stream<Item = T> + Unpin>, settings: ChokeSettings) -> Self {
        if VERBOSE {
            debug!(?settings, "creating new ChokeStream");
        }
        let ordering = settings.ordering.unwrap_or_default();
        let mut stream = ChokeStream {
            stream,
            stream_ended: false,
            queue: Queue::queue_for_ordering(ordering),
            latency_distribution: None,
            drop_probability: 0.0,
            corrupt_probability: 0.0,
            duplicate_probability: 0.0,
            bandwidth_limit: None,
            timer: None,
            ordering,
            settings_rx: None,
            has_dropped_item: false,
            total_packets: 0,
            dropped_packets: 0,
            packets_per_second: 0,
            debug_timer: interval(Duration::from_secs_f64(2.5)),
        };
        stream.apply_settings(settings);
        stream
    }

    pub fn apply_settings(&mut self, settings: ChokeSettings) {
        debug!(?settings, "applying settings");

        if let Some(settings_rx) = settings.settings_rx {
            self.settings_rx = Some(settings_rx);
        }
        if let Some(latency_distribution) = settings.latency_distribution {
            self.latency_distribution = latency_distribution;
        }
        if let Some(drop_probability) = settings.drop_probability {
            self.drop_probability = drop_probability;
        }
        if let Some(corrupt_probability) = settings.corrupt_probability {
            self.corrupt_probability = corrupt_probability;
        }
        if let Some(duplicate_probability) = settings.duplicate_probability {
            self.duplicate_probability = duplicate_probability;
        }
        if let Some(ordering) = settings.ordering {
            if ordering != self.ordering {
                self.ordering = ordering;
                let old_queue = std::mem::replace(&mut self.queue, Queue::queue_for_ordering(ordering));
                old_queue.drain_into(&mut self.queue);
            }
        }
        if let Some(bandwidth_limit) = settings.bandwidth_limit {
            match (&mut self.bandwidth_limit, bandwidth_limit) {
                (Some(existing), Some(updated)) if existing.same_limiter_config(&updated) => {
                    existing.drop_ratio = updated.drop_ratio;
                }
                (_, updated) => {
                    self.bandwidth_limit = updated;
                    self.timer = None;
                }
            }
        }
    }

    pub(crate) fn pending(&self) -> bool {
        self.queue.pending()
    }

    pub(crate) fn has_dropped_item(&self) -> bool {
        self.has_dropped_item
    }

    pub(crate) fn reset_dropped_item(&mut self) {
        self.has_dropped_item = false;
    }

    pub(crate) fn backpressure(&self) -> bool {
        self.ordering == ChokeSettingsOrder::Backpressure
    }
}

enum Queue<T> {
    Unordered(UnorderedQueue<T>),
    Ordered(OrderedQueue<T>),
}

impl<T: ChokeItem> Queue<T> {
    fn queue_for_ordering(ordering: ChokeSettingsOrder) -> Self {
        match ordering {
            ChokeSettingsOrder::Ordered => Queue::Ordered(OrderedQueue {
                queue: VecDeque::new(),
                delayed: 0,
                total_bytes: 0,
            }),
            ChokeSettingsOrder::Unordered | ChokeSettingsOrder::Backpressure => Queue::Unordered(UnorderedQueue {
                queue: VecDeque::new(),
                ready_bytes: 0,
                delay_queue: BTreeMap::new(),
            }),
        }
    }

    fn drain_into(self, target: &mut Self) {
        match self {
            Queue::Ordered(q) => {
                for (instant, item) in q.queue {
                    target.push_back_at(item, instant);
                }
            }
            Queue::Unordered(q) => {
                for item in q.queue {
                    target.push_back_at(item, None);
                }
                for (instant, items) in q.delay_queue {
                    for item in items {
                        target.push_back_at(item, Some(instant));
                    }
                }
            }
        }
    }

    fn queued(&self) -> usize {
        match self {
            Queue::Unordered(q) => q.queued(),
            Queue::Ordered(q) => q.queued(),
        }
    }

    fn delayed(&self) -> usize {
        match self {
            Queue::Unordered(q) => q.delayed(),
            Queue::Ordered(q) => q.delayed(),
        }
    }

    fn pending(&self) -> bool {
        match self {
            Queue::Unordered(q) => q.pending(),
            Queue::Ordered(q) => q.pending(),
        }
    }

    fn ready_bytes_at(&self, now: Instant) -> usize {
        match self {
            Queue::Unordered(q) => q.ready_bytes,
            Queue::Ordered(q) => q.ready_bytes_at(now),
        }
    }

    fn has_ready_at(&self, now: Instant) -> bool {
        match self {
            Queue::Unordered(q) => !q.queue.is_empty(),
            Queue::Ordered(q) => q.has_ready_at(now),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Queue::Unordered(q) => q.deadline(),
            Queue::Ordered(q) => q.deadline(),
        }
    }

    fn expire(&mut self, now: Instant) {
        match self {
            Queue::Unordered(q) => q.expire(now),
            Queue::Ordered(_) => {}
        }
    }

    fn pop_front(&mut self, now: Instant) -> Option<T> {
        match self {
            Queue::Unordered(q) => q.pop_front(),
            Queue::Ordered(q) => q.pop_front(now),
        }
    }

    fn push_front(&mut self, item: T, delay: Option<Duration>, now: Instant) {
        match self {
            Queue::Unordered(q) => q.push_front(item, delay, now),
            Queue::Ordered(q) => q.push(true, item, delay.map(|d| now + d)),
        }
    }

    fn push_back(&mut self, item: T, delay: Option<Duration>, now: Instant) {
        self.push_back_at(item, delay.map(|d| now + d));
    }

    fn push_back_at(&mut self, item: T, deadline: Option<Instant>) {
        match self {
            Queue::Unordered(q) => q.push_back_at(item, deadline),
            Queue::Ordered(q) => q.push(false, item, deadline),
        }
    }
}

struct UnorderedQueue<T> {
    queue: VecDeque<T>,
    ready_bytes: usize,
    delay_queue: BTreeMap<Instant, VecDeque<T>>,
}

impl<T: ChokeItem> UnorderedQueue<T> {
    fn queued(&self) -> usize {
        self.queue.len()
    }

    fn delayed(&self) -> usize {
        self.delay_queue.values().map(VecDeque::len).sum()
    }

    fn pending(&self) -> bool {
        !self.queue.is_empty() || !self.delay_queue.is_empty()
    }

    fn deadline(&self) -> Option<Instant> {
        self.delay_queue.keys().next().copied()
    }

    fn expire(&mut self, now: Instant) {
        while let Some(first_key) = self.delay_queue.keys().next().copied() {
            if first_key > now {
                break;
            }
            if let Some(items) = self.delay_queue.remove(&first_key) {
                for item in items {
                    self.ready_bytes = self.ready_bytes.saturating_add(item.byte_len());
                    self.queue.push_back(item);
                }
            }
        }
    }

    fn pop_front(&mut self) -> Option<T> {
        let item = self.queue.pop_front()?;
        self.ready_bytes = self.ready_bytes.saturating_sub(item.byte_len());
        Some(item)
    }

    fn push_front(&mut self, item: T, delay: Option<Duration>, now: Instant) {
        if let Some(delay) = delay {
            let instant = now + delay;
            self.delay_queue.entry(instant).or_default().push_front(item);
        } else {
            self.ready_bytes = self.ready_bytes.saturating_add(item.byte_len());
            self.queue.push_front(item);
        }
    }

    fn push_back_at(&mut self, item: T, deadline: Option<Instant>) {
        if let Some(instant) = deadline {
            self.delay_queue.entry(instant).or_default().push_back(item);
        } else {
            self.ready_bytes = self.ready_bytes.saturating_add(item.byte_len());
            self.queue.push_back(item);
        }
    }
}

struct OrderedQueue<T> {
    queue: VecDeque<(Option<Instant>, T)>,
    delayed: usize,
    total_bytes: usize,
}

impl<T: ChokeItem> OrderedQueue<T> {
    fn queued(&self) -> usize {
        self.queue.len()
    }

    fn delayed(&self) -> usize {
        self.delayed
    }

    fn pending(&self) -> bool {
        !self.queue.is_empty()
    }

    fn has_ready_at(&self, now: Instant) -> bool {
        match self.queue.front() {
            Some((Some(instant), _)) => *instant <= now,
            Some((None, _)) => true,
            None => false,
        }
    }

    fn ready_bytes_at(&self, now: Instant) -> usize {
        if self.delayed == 0 {
            return self.total_bytes;
        }
        let mut bytes = 0usize;
        for (instant, item) in &self.queue {
            if instant.is_some_and(|deadline| deadline > now) {
                break;
            }
            bytes = bytes.saturating_add(item.byte_len());
        }
        bytes
    }

    fn deadline(&self) -> Option<Instant> {
        self.queue.front().and_then(|(instant, _)| *instant)
    }

    fn pop_front(&mut self, now: Instant) -> Option<T> {
        match self.queue.front() {
            Some((Some(instant), _)) if *instant > now => None,
            Some((Some(_), _)) => {
                self.delayed -= 1;
                let (_, item) = self.queue.pop_front()?;
                self.total_bytes = self.total_bytes.saturating_sub(item.byte_len());
                Some(item)
            }
            _ => {
                let (_, item) = self.queue.pop_front()?;
                self.total_bytes = self.total_bytes.saturating_sub(item.byte_len());
                Some(item)
            }
        }
    }

    fn push(&mut self, front: bool, item: T, deadline: Option<Instant>) {
        self.total_bytes = self.total_bytes.saturating_add(item.byte_len());
        let entry = if let Some(instant) = deadline {
            self.delayed += 1;
            (Some(instant), item)
        } else {
            (None, item)
        };
        if front {
            self.queue.push_front(entry);
        } else {
            self.queue.push_back(entry)
        };
    }
}

impl<T> Stream for ChokeStream<T>
where
    T: ChokeItem,
{
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if VERBOSE {
            debug!(
                queued = self.queue.queued(),
                delayed = self.queue.delayed(),
                "poll_next"
            );
        }

        let this = self.get_mut();

        while let Some(settings_rx) = this.settings_rx.as_mut() {
            match settings_rx.poll_recv(cx) {
                Poll::Ready(Some(new_settings)) => {
                    debug!(?new_settings, "settings changed");
                    this.apply_settings(new_settings);
                }
                Poll::Ready(None) => {
                    this.settings_rx = None;
                    break;
                }
                Poll::Pending => break,
            }
        }

        if this.debug_timer.poll_tick(cx).is_ready() {
            this.debug_timer.reset();
            debug!(
                queued = this.queue.queued(),
                delayed = this.queue.delayed(),
                packets_per_second = %this.packets_per_second,
                total_packets = %this.total_packets,
                dropped_packets = %this.dropped_packets,
                ordering = ?this.ordering,
                "packets per second"
            );
            this.packets_per_second = 0;
        }

        let now = Instant::now();
        let mut rng = rand::rng();

        // Expire delayed packets before checking backlog overflow for newly arriving packets.
        this.queue.expire(now);

        // First, take packets from the receiver and process them.
        if !this.stream_ended && (!this.backpressure() || !this.queue.pending()) {
            if VERBOSE {
                debug!("waiting for packets from inner stream");
            }
            loop {
                match this.stream.poll_next_unpin(cx) {
                    Poll::Ready(Some(mut packet)) => {
                        if VERBOSE {
                            debug!(bytes = %packet.byte_len(), "received packet");
                        }

                        let ready_bytes = this.queue.ready_bytes_at(now);
                        let bandwidth_drop = this.bandwidth_limit.as_mut().is_some_and(|limit| {
                            limit.limiter.is_overflow_at(now, ready_bytes) && rng.random::<f64>() < limit.drop_ratio
                        });

                        // Simulate packet loss
                        if bandwidth_drop || rng.random::<f64>() < this.drop_probability {
                            if VERBOSE {
                                debug!("dropped packet bandwith_drop={bandwidth_drop}");
                            }
                            this.dropped_packets += 1;
                            this.has_dropped_item = true;
                            continue;
                        }

                        // Simulate packet corruption
                        if rng.random::<f64>() < this.corrupt_probability {
                            packet.corrupt();
                        }

                        // Simulate latency using the user-defined distribution
                        let delay = this.latency_distribution.as_mut().and_then(|latency_fn| latency_fn());

                        // Simulate packet duplication
                        let duplicate = (rng.random::<f64>() < this.duplicate_probability)
                            .then(|| {
                                if let Some(packet) = packet.duplicate() {
                                    if VERBOSE {
                                        debug!("duplicated packet");
                                    }
                                    Some(packet)
                                } else {
                                    warn!("Failed to duplicate packet");
                                    None
                                }
                            })
                            .flatten();

                        // Insert the packet into the queue with the calculated delay
                        this.queue.push_back(packet, delay, now);
                        if let Some(duplicate) = duplicate {
                            this.queue.push_back(duplicate, None, now);
                        }

                        if this.backpressure() && this.queue.pending() {
                            break;
                        }
                    }

                    Poll::Ready(None) => {
                        this.stream_ended = true;
                        break;
                    }

                    Poll::Pending => {
                        // No more packets to read at the moment
                        break;
                    }
                }
            }
        }

        if this.stream_ended && !this.queue.pending() {
            this.timer = None;
            return Poll::Ready(None);
        }

        // Retrieve packets from the normal or delay queue
        if VERBOSE {
            debug!(pending = this.queue.pending(), "retrieving packet");
        }
        let mut blocked_by_bandwidth = false;
        if let Some(packet) = this.queue.pop_front(now) {
            let limited = this.bandwidth_limit.as_mut().is_some_and(|limit| {
                if !limit.limiter.is_limited_at(now) {
                    limit.limiter.add_request_at(packet.byte_len(), now);
                    false
                } else {
                    limit.limiter.mark_backlogged();
                    true
                }
            });

            if limited {
                if VERBOSE {
                    debug!(i = %this.total_packets, "bandwidth limit reached");
                }
                this.queue.push_front(packet, None, now);
                blocked_by_bandwidth = true;
            } else {
                if VERBOSE {
                    debug!("emitting packet");
                }

                this.total_packets += 1;
                this.packets_per_second += 1;
                if !this.queue.has_ready_at(now) {
                    if let Some(limit) = this.bandwidth_limit.as_mut() {
                        limit.limiter.clear_backlog();
                    }
                }

                return Poll::Ready(Some(packet));
            }
        }

        if VERBOSE {
            debug!(
                queue = this.queue.queued(),
                delayed = this.queue.delayed(),
                "Poll::Pending"
            );
        }

        if this.pending() {
            let deadline = if blocked_by_bandwidth {
                this.bandwidth_limit.as_ref().and_then(|limit| limit.limiter.deadline())
            } else {
                this.queue.deadline()
            };

            let now = Instant::now();
            match deadline {
                Some(deadline) if deadline > now => {
                    match &mut this.timer {
                        Some((scheduled, timer)) => {
                            if *scheduled != deadline {
                                *scheduled = deadline;
                                timer.as_mut().reset(deadline);
                            }
                        }
                        None => {
                            this.timer = Some((deadline, Box::pin(sleep_until(deadline))));
                        }
                    }
                    if let Some((_, timer)) = this.timer.as_mut() {
                        if timer.as_mut().poll(cx).is_ready() {
                            cx.waker().wake_by_ref();
                        }
                    }
                }
                _ => {
                    cx.waker().wake_by_ref();
                }
            }
            Poll::Pending
        } else {
            if let Some(limit) = this.bandwidth_limit.as_mut() {
                limit.limiter.clear_backlog();
            }
            Poll::Pending
        }
    }
}
