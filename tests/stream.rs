use bytes::Bytes;
use chokepoint::{
    BandwidthLimitMode,
    ChokeSettings,
    ChokeSettingsOrder,
    ChokeStream,
};
use futures::stream::StreamExt;
use std::time::{
    Duration,
    Instant,
};
use tokio::sync::mpsc;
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
#[test_macro(tokio::test)]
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

#[tokio::test]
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

    // Every consecutive packet must be spaced ~50ms apart (not emitted in an immediate burst).
    for pair in arrivals.windows(2) {
        let gap = pair[1].1.saturating_duration_since(pair[0].1);
        assert!(
            gap >= Duration::from_millis(35) && gap <= Duration::from_millis(90),
            "expected ~50ms steady spacing, got {gap:?}"
        );
    }

    let total = arrivals.last().unwrap().1.saturating_duration_since(arrivals[0].1);
    assert!(
        total >= Duration::from_millis(180) && total <= Duration::from_millis(280),
        "expected ~200ms total span for 4 gaps of 50ms, got {total:?}"
    );
}

#[tokio::test]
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
    // 4 gaps * 30ms = 120ms. Coarse 20ms polling would stretch each 30ms gap to 40ms (~160ms+).
    let total = arrivals.last().unwrap().saturating_duration_since(arrivals[0]);
    assert!(
        total >= Duration::from_millis(105) && total < Duration::from_millis(145),
        "expected ~120ms exact pacing (not 160ms quantized to 20ms), got {total:?}"
    );
}

#[tokio::test]
async fn bursty_bandwidth_limit_allows_1s_window_burst_then_waits() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 5,000 B/s bursty window with 1,000 B packets: 5 packets burst immediately, 6th waits ~1s.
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
    let burst_span = arrivals[4].saturating_duration_since(arrivals[0]);
    assert!(
        burst_span < Duration::from_millis(100),
        "expected first 5 packets to burst within 1s window, took {burst_span:?}"
    );
    let stall_gap = arrivals[5].saturating_duration_since(arrivals[4]);
    assert!(
        stall_gap >= Duration::from_millis(900) && stall_gap <= Duration::from_millis(1_200),
        "expected ~1s window wait before 6th packet, got {stall_gap:?}"
    );
}

#[tokio::test]
async fn steady_bandwidth_drop_probability_drops_packets_while_link_is_busy() {
    let (tx, rx) = mpsc::unbounded_channel();
    // 10,000 B/s with 1,000 B packets => 100ms busy after each emitted packet; drop_ratio = 1.0.
    let mut stream = ChokeStream::new(
        Box::new(UnboundedReceiverStream::new(rx)),
        ChokeSettings::default().set_bandwidth_limit(Some(10_000), 1.0),
    );

    // Packet 0 arrives while link is idle -> emitted immediately, link busy for 100ms.
    tx.send(Bytes::from(vec![0u8; 1_000])).unwrap();
    let p0 = stream.next().await.unwrap();
    assert_eq!(p0[0], 0);

    // Packet 1 arrives 10ms later while link is busy -> dropped (drop_ratio = 1.0).
    tokio::time::sleep(Duration::from_millis(10)).await;
    tx.send(Bytes::from(vec![1u8; 1_000])).unwrap();
    // Give stream a chance to poll and drop packet 1 before link becomes free.
    assert!(tokio::time::timeout(Duration::from_millis(20), stream.next())
        .await
        .is_err());

    // Wait until the 100ms serialization finishes, then send packet 2 -> must pass!
    tokio::time::sleep(Duration::from_millis(90)).await;
    tx.send(Bytes::from(vec![2u8; 1_000])).unwrap();
    drop(tx);

    let p2 = stream.next().await.unwrap();
    assert_eq!(p2[0], 2);
    assert!(stream.next().await.is_none());
}

#[tokio::test]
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
    let p1 = tokio::time::timeout(Duration::from_millis(500), stream.next())
        .await
        .expect("live settings update should wake sleeping stream immediately")
        .unwrap();
    update_task.await.unwrap();

    assert_eq!(p1[0], 1);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "expected immediate wake after clearing limit, took {:?}",
        started.elapsed()
    );
}
