use crate::{
    item::ChokeItem,
    ChokeSettings,
    ChokeStream,
};
use futures::{
    Sink,
    SinkExt,
    StreamExt,
};
use std::{
    pin::Pin,
    task::{
        ready,
        Context,
        Poll,
    },
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;

const VERBOSE: bool = false;

/// A [`futures::Sink`] that uses an underlying [`ChokeStream`] to control how items are forwarded to the inner sink.
///
/// Note on flushing: [`Sink::poll_flush`] forwards all items currently ready in the underlying
/// [`ChokeStream`] and flushes the inner sink, returning `Poll::Ready(Ok(()))` even while delayed
/// or bandwidth-paced items remain in the shaper queue (so callers using `SinkExt::send` in a loop
/// can enqueue concurrent items for reordering). Call [`Sink::poll_close`] to wait until all
/// remaining queued items drain, or drive a [`ChokeStream`] in a background task if items must
/// continue draining while the caller is idle.
#[allow(clippy::type_complexity)]
#[pin_project]
pub struct ChokeSink<Si, T>
where
    Si: Sink<T> + Unpin,
{
    /// The inner sink that gets written to.
    sink: Si,
    /// The choke stream that controls how items are forwarded to the inner sink.
    choke_stream: ChokeStream<T>,
    sender: Option<mpsc::UnboundedSender<T>>,
    stream_closed: bool,
}

impl<Si, T> ChokeSink<Si, T>
where
    Si: Sink<T> + Unpin,
    T: ChokeItem,
{
    pub fn new(sink: Si, settings: ChokeSettings) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let stream = Box::new(UnboundedReceiverStream::new(rx));
        Self {
            sink,
            sender: Some(tx),
            choke_stream: ChokeStream::new(stream, settings),
            stream_closed: false,
        }
    }

    pub fn into_inner(self) -> Si {
        self.sink
    }
}

impl<Si, T> ChokeSink<Si, T>
where
    Si: Sink<T> + Unpin + 'static,
    T: ChokeItem + Send + 'static,
{
    /// Drain any items currently ready from `choke_stream` into `sink` and flush `sink`.
    fn poll_drain(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Si::Error>> {
        let mut sink_pending = false;
        loop {
            match self.sink.poll_ready_unpin(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => {
                    sink_pending = true;
                    break;
                }
            }

            match self.choke_stream.poll_next_unpin(cx) {
                Poll::Ready(Some(item)) => {
                    if VERBOSE {
                        debug!(pending = %self.choke_stream.pending(), "poll_drain: got item");
                    }
                    if let Err(err) = self.sink.start_send_unpin(item) {
                        return Poll::Ready(Err(err));
                    }
                }
                Poll::Ready(None) => {
                    self.stream_closed = true;
                    break;
                }
                Poll::Pending => {
                    if self.choke_stream.has_dropped_item() {
                        self.choke_stream.reset_dropped_item();
                    }
                    break;
                }
            }
        }

        ready!(self.sink.poll_flush_unpin(cx))?;
        if sink_pending {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

impl<Si, T> Sink<T> for ChokeSink<Si, T>
where
    Si: Sink<T> + Unpin + 'static,
    T: ChokeItem + Send + 'static,
{
    type Error = Si::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if VERBOSE {
            debug!(
                backpressure = %self.choke_stream.backpressure(),
                pending = %self.choke_stream.pending(),
                "poll_ready"
            );
        }
        if self.choke_stream.backpressure() && self.choke_stream.pending() {
            ready!(self.as_mut().poll_drain(cx))?;
            if self.choke_stream.pending() {
                return Poll::Pending;
            }
        }
        self.sink.poll_ready_unpin(cx)
    }

    fn start_send(self: Pin<&mut Self>, item: T) -> Result<(), Self::Error> {
        if VERBOSE {
            debug!(pending = %self.choke_stream.pending(), "start_send");
        }
        self.sender
            .as_ref()
            .expect("cannot send to closed ChokeSink")
            .send(item)
            .expect("the stream owns the receiver");
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if VERBOSE {
            debug!(pending = %self.choke_stream.pending(), "poll_flush");
        }
        self.poll_drain(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if VERBOSE {
            debug!(pending = %self.choke_stream.pending(), "poll_close");
        }

        // Close the input channel so `choke_stream` terminates once all queued items drain.
        self.sender = None;

        if !self.stream_closed {
            ready!(self.as_mut().poll_drain(cx))?;
            if !self.stream_closed {
                return Poll::Pending;
            }
        }

        self.sink.poll_close_unpin(cx)
    }
}
