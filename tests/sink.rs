use chokepoint::{
    normal_distribution,
    BandwidthLimitMode,
    ChokeSettings,
    ChokeSettingsOrder,
    ChokeSink,
};
use chokepoint_test_helpers::*;
use futures::SinkExt as _;
use std::time::Duration;

#[tokio::test]
async fn unchanged() {
    let mut sink = ChokeSink::new(TestSink::default(), Default::default());

    for i in 0..10usize {
        sink.send(TestPayload::new(i, 1)).await.unwrap();
    }

    sink.close().await.unwrap();

    let received = sink
        .into_inner()
        .received
        .into_inner()
        .into_iter()
        .map(|(_, TestPayload { i, .. })| i)
        .collect::<Vec<_>>();

    assert_eq!(received.len(), 10);
    assert_eq!(received, (0..10).collect::<Vec<_>>());
}

#[tokio::test]
async fn let_it_sink_in() {
    let mut sink = ChokeSink::new(
        TestSink::default(),
        ChokeSettings::default()
            .set_latency_distribution(normal_distribution(5.0, 10.0, 100.0))
            .set_ordering(Some(ChokeSettingsOrder::Unordered)),
    );

    for i in 0..10usize {
        sink.send(TestPayload::new(i, 1)).await.unwrap();
    }

    sink.close().await.unwrap();

    let mut received = sink
        .into_inner()
        .received
        .into_inner()
        .into_iter()
        .map(|(_, TestPayload { i, .. })| i)
        .collect::<Vec<_>>();
    received.sort();

    assert_eq!(received.len(), 10, "{:?}", received);
    assert_eq!(received, (0..10).collect::<Vec<_>>(), "{:?}", received);
}

#[tokio::test]
async fn sink_with_a_hole() {
    let mut sink = ChokeSink::new(
        TestSink::default(),
        ChokeSettings::default().set_drop_probability(Some(0.5)),
    );

    for i in 0..10usize {
        sink.send(TestPayload::new(i, 1)).await.unwrap();
    }

    sink.close().await.unwrap();

    let received = sink
        .into_inner()
        .received
        .into_inner()
        .into_iter()
        .map(|(_, TestPayload { i, .. })| i)
        .collect::<Vec<_>>();

    assert!(received.len() < 10);
}

#[tokio::test]
async fn sink_steady_pacing_drains_all_fed_items_at_wire_rate_on_close() {
    // 20,000 B/s with 1,000 B payloads => 50ms per payload.
    let mut sink = ChokeSink::new(
        TestSink::default(),
        ChokeSettings::default().set_bandwidth_limit_with_mode(Some(20_000), 0.0, BandwidthLimitMode::Steady),
    );

    for i in 0..5usize {
        sink.feed(TestPayload::new(i, 1_000)).await.unwrap();
    }
    sink.close().await.unwrap();

    let received = sink.into_inner().received.into_inner();
    assert_eq!(received.len(), 5);
    assert_eq!(
        received.iter().map(|(_, p)| p.i).collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );

    for pair in received.windows(2) {
        let gap = (pair[1].0 - pair[0].0).to_std().unwrap_or(Duration::ZERO);
        assert!(
            gap >= Duration::from_millis(35) && gap <= Duration::from_millis(90),
            "expected ~50ms steady spacing on sink, got {gap:?}"
        );
    }
}
