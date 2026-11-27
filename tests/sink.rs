use chokepoint::{
    normal_distribution,
    BandwidthLimitMode,
    ChokeSettings,
    ChokeSettingsOrder,
    ChokeSink,
};
use chokepoint_test_helpers::*;
use futures::{
    Sink,
    SinkExt as _,
};
use std::{
    convert::Infallible,
    pin::Pin,
    task::{
        Context,
        Poll,
    },
    time::Duration,
};
use tokio::time::Instant;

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

#[tokio::test(start_paused = true)]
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

#[derive(Default)]
struct TokioTimeSink {
    received: Vec<(Instant, usize)>,
}

impl Sink<TestPayload> for TokioTimeSink {
    type Error = Infallible;

    fn poll_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: TestPayload) -> Result<(), Self::Error> {
        self.received.push((Instant::now(), item.i));
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(start_paused = true)]
async fn sink_steady_pacing_drains_all_fed_items_at_wire_rate_on_close() {
    // 20,000 B/s with 1,000 B payloads => 50ms per payload.
    let mut sink = ChokeSink::new(
        TokioTimeSink::default(),
        ChokeSettings::default().set_bandwidth_limit_with_mode(Some(20_000), 0.0, BandwidthLimitMode::Steady),
    );

    for i in 0..5usize {
        sink.feed(TestPayload::new(i, 1_000)).await.unwrap();
    }
    sink.close().await.unwrap();

    let received = sink.into_inner().received;
    assert_eq!(received.len(), 5);
    assert_eq!(
        received.iter().map(|(_, i)| *i).collect::<Vec<_>>(),
        vec![0, 1, 2, 3, 4]
    );

    for pair in received.windows(2) {
        let gap = pair[1].0.saturating_duration_since(pair[0].0);
        assert_eq!(gap, Duration::from_millis(50));
    }
}
