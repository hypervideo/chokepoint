use bytes::Bytes;
use chokepoint::{
    BandwidthLimitMode,
    ChokeSettings,
    ChokeSettingsOrder,
    ChokeStream,
};
use futures::stream::StreamExt;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::Instant,
};
use tokio_stream::wrappers::UnboundedReceiverStream;

#[tokio::test]
async fn delivery_without_modifications() {
    let (tx, rx) = mpsc::unbounded_channel();
    let traffic_shaper = ChokeStream::new(Box::new(UnboundedReceiverStream::new(rx)), Default::default());

    tokio::spawn(async move {
        for i in 0..10usize {
            tx.send(Bytes::from(i.to_le_bytes().to_vec())).unwrap();
        }
    });

    let output = traffic_shaper
        .map(|packet| usize::from_le_bytes(packet[0..8].try_into().unwrap()))
        .collect::<Vec<_>>()
        .await;

    assert_eq!(output, (0..10).collect::<Vec<_>>());
}

#[yare::parameterized(
        unordered = { ChokeSettingsOrder::Unordered, vec![2, 3, 1] },
        ordered = { ChokeSettingsOrder::Ordered, vec![1, 2, 3] },
        // backpressure = { ChokeSettingsOrder::Backpressure, vec![1, 2, 3] }
    )]
#[test_macro(tokio::test(start_paused = true))]
async fn ordering(ordering: ChokeSettingsOrder, expected: Vec<usize>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default()
            .set_ordering(Some(ordering))
            .set_latency_distribution(Some({
                let mut n = 0;
                move || {
                    n += 1;
                    match n {
                        1 => Some(Duration::from_millis(150)),
                        2 => Some(Duration::from_millis(50)),
                        3 => Some(Duration::from_millis(100)),
                        _ => None,
                    }
                }
            })),
    );

    tx.send(Bytes::from(1usize.to_le_bytes().to_vec())).unwrap();
    tx.send(Bytes::from(2usize.to_le_bytes().to_vec())).unwrap();
    tx.send(Bytes::from(3usize.to_le_bytes().to_vec())).unwrap();
    drop(tx);

    let output = stream
        .map(|packet| usize::from_le_bytes(packet[0..8].try_into().unwrap()))
        .collect::<Vec<_>>()
        .await;

    assert_eq!(output, expected);
}

#[tokio::test(start_paused = true)]
async fn steady_bandwidth_limit_paces_evenly_by_default() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 20,000 B/s with 1,000 B packets => 50ms per packet.
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default().set_bandwidth_limit(Some(20_000), 0.0),
    );

    for i in 0..5u8 {
        tx.send(Bytes::from(vec![i; 1_000])).unwrap();
    }
    drop(tx);

    let mut arrivals = Vec::new();
    while let Some(packet) = stream.next().await {
        arrivals.push((packet[0], Instant::now()));
    }

    assert_eq!(arrivals.len(), 5);
    assert_eq!(
        arrivals.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );

    for pair in arrivals.windows(2) {
        let gap = pair[1].1.saturating_duration_since(pair[0].1);
        assert_eq!(gap, Duration::from_millis(50));
    }
    assert_eq!(
        arrivals.last().unwrap().1.saturating_duration_since(arrivals[0].1),
        Duration::from_millis(200)
    );
}

#[tokio::test(start_paused = true)]
async fn steady_bandwidth_limit_wakes_at_exact_deadline_not_20ms_steps() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 100,000 B/s with 3,000 B packets => 30ms per packet (not a multiple of 20ms).
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default().set_bandwidth_limit(Some(100_000), 0.0),
    );

    for i in 0..5u8 {
        tx.send(Bytes::from(vec![i; 3_000])).unwrap();
    }
    drop(tx);

    let mut arrivals = Vec::new();
    while let Some(_packet) = stream.next().await {
        arrivals.push(Instant::now());
    }

    assert_eq!(arrivals.len(), 5);
    for pair in arrivals.windows(2) {
        assert_eq!(pair[1].saturating_duration_since(pair[0]), Duration::from_millis(30));
    }
    assert_eq!(
        arrivals.last().unwrap().saturating_duration_since(arrivals[0]),
        Duration::from_millis(120)
    );
}

#[tokio::test(start_paused = true)]
async fn bursty_bandwidth_limit_allows_1s_window_burst_then_waits() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 5,000 B/s bursty window with 1,000 B packets: 5 packets burst immediately, 6th waits 1s.
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default().set_bandwidth_limit_with_mode(Some(5_000), 0.0, BandwidthLimitMode::Bursty),
    );

    for i in 0..6u8 {
        tx.send(Bytes::from(vec![i; 1_000])).unwrap();
    }
    drop(tx);

    let mut arrivals = Vec::new();
    while let Some(_packet) = stream.next().await {
        arrivals.push(Instant::now());
    }

    assert_eq!(arrivals.len(), 6);
    assert_eq!(arrivals[4].saturating_duration_since(arrivals[0]), Duration::ZERO);
    assert_eq!(
        arrivals[5].saturating_duration_since(arrivals[4]),
        Duration::from_secs(1)
    );
}

#[tokio::test(start_paused = true)]
async fn steady_overflow_drop_absorbs_small_burst_and_drops_excess_backlog() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 50,000 B/s with 1,000 B packets => 20ms per packet. 100ms overflow threshold holds 5 packets.
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default().set_bandwidth_limit(Some(50_000), 1.0),
    );

    // Send 3 packets back-to-back (60ms total <= 100ms threshold): none should be dropped even with drop_ratio = 1.0.
    for i in 0..3u8 {
        tx.send(Bytes::from(vec![i; 1_000])).unwrap();
    }

    let p0 = stream.next().await.unwrap();
    let p1 = stream.next().await.unwrap();
    let p2 = stream.next().await.unwrap();
    assert_eq!([p0[0], p1[0], p2[0]], [0, 1, 2]);

    // Wait for link to go idle, then flood 10 packets at once (200ms > 100ms threshold).
    tokio::time::sleep(Duration::from_millis(50)).await;
    for i in 10..20u8 {
        tx.send(Bytes::from(vec![i; 1_000])).unwrap();
    }
    drop(tx);

    let received: Vec<u8> = stream.map(|p| p[0]).collect().await;
    // First 6 packets enter before queued ready_bytes exceeds 100ms (0, 20, 40, 60, 80, 100ms);
    // remaining 4 see 120ms > 100ms and are dropped.
    assert_eq!(received, vec![10, 11, 12, 13, 14, 15]);
}

#[tokio::test(start_paused = true)]
async fn steady_mode_with_latency_does_not_give_idle_burst_credit() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 20,000 B/s => 1,000 B takes 50ms. Fixed 200ms latency.
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default()
            .set_bandwidth_limit(Some(20_000), 0.0)
            .set_latency_distribution(Some(|| Some(Duration::from_millis(200)))),
    );

    // First pair causes a bandwidth block (sets backlogged) then drains.
    tx.send(Bytes::from(vec![0u8; 1_000])).unwrap();
    tx.send(Bytes::from(vec![1u8; 1_000])).unwrap();
    assert_eq!(stream.next().await.unwrap()[0], 0);
    assert_eq!(stream.next().await.unwrap()[0], 1);

    // Send two packets 100ms apart (each delayed 200ms). Neither should leave early.
    tokio::time::sleep(Duration::from_millis(100)).await;
    tx.send(Bytes::from(vec![2u8; 1_000])).unwrap();
    tx.send(Bytes::from(vec![3u8; 1_000])).unwrap();
    drop(tx);

    let p2 = stream.next().await.unwrap();
    let t2 = Instant::now();
    let p3 = stream.next().await.unwrap();
    let t3 = Instant::now();

    assert_eq!([p2[0], p3[0]], [2, 3]);
    assert_eq!(t3.saturating_duration_since(t2), Duration::from_millis(50));
}

#[tokio::test(start_paused = true)]
async fn live_settings_update_switches_mode_and_wakes_sleeping_stream() {
    let (tx, rx) = mpsc::unbounded_channel();
    // Very slow steady limit: 100 B/s with 1,000 B packets => 10s wait after packet 0.
    let mut settings = ChokeSettings::default().set_bandwidth_limit(Some(100), 0.0);
    let updater = settings.settings_updater();
    let mut stream = ChokeStream::new(Box::new(UnboundedReceiverStream::new(rx)), settings);

    tx.send(Bytes::from(vec![0u8; 1_000])).unwrap();
    tx.send(Bytes::from(vec![1u8; 1_000])).unwrap();
    drop(tx);

    let p0 = stream.next().await.unwrap();
    assert_eq!(p0[0], 0);

    // Packet 1 would sleep 10s, so update settings to lift the bandwidth limit while awaiting it.
    let update_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        updater
            .send(ChokeSettings::default().set_bandwidth_limit(None, 0.0))
            .await
            .unwrap();
    });

    let started = Instant::now();
    let p1 = stream.next().await.unwrap();
    update_task.await.unwrap();

    assert_eq!(p1[0], 1);
    assert_eq!(started.elapsed(), Duration::from_millis(30));
}

#[tokio::test(start_paused = true)]
async fn live_settings_update_keeps_limiter_state_and_migrates_queue_on_order_change() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 5,000 B/s bursty window: 5 x 1,000 B exhausts the 1s window.
    let mut settings = ChokeSettings::default()
        .set_ordering(Some(ChokeSettingsOrder::Ordered))
        .set_bandwidth_limit_with_mode(Some(5_000), 0.0, BandwidthLimitMode::Bursty);
    let updater = settings.settings_updater();
    let mut stream = ChokeStream::new(Box::new(UnboundedReceiverStream::new(rx)), settings);

    for i in 0..6u8 {
        tx.send(Bytes::from(vec![i; 1_000])).unwrap();
    }
    drop(tx);

    for expected in 0..5u8 {
        assert_eq!(stream.next().await.unwrap()[0], expected);
    }
    let burst_end = Instant::now();

    // Update ordering + drop_ratio while keeping same rate & mode: packet 5 must NOT be dropped and
    // must still wait out the existing 1s bursty window rather than resetting it.
    updater
        .send(
            ChokeSettings::default()
                .set_ordering(Some(ChokeSettingsOrder::Unordered))
                .set_bandwidth_limit_with_mode(Some(5_000), 0.5, BandwidthLimitMode::Bursty),
        )
        .await
        .unwrap();

    let p5 = stream.next().await.unwrap();
    assert_eq!(p5[0], 5);
    assert_eq!(
        Instant::now().saturating_duration_since(burst_end),
        Duration::from_secs(1)
    );
}
