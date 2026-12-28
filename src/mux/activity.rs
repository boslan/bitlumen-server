//! Per-connection activity behind the policy table at the top of `mux.rs`: whether a request is in flight and
//! whether the socket is still flushing a response tail. The idle timer closes only a connection with nothing in
//! flight and nothing left to flush; nothing here ever closes a connection that is serving a response.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

#[derive(Debug, Clone, Copy)]
pub(super) struct ActivityLimits {
    /// Nothing in flight and nothing left to flush for this long closes the connection.
    pub(super) idle: Duration,
    /// A handler waiting this long for the next request-body bytes gets a body error.
    pub(super) body_stall: Duration,
}

struct State {
    in_flight: usize,
    idle_since: Instant,
    write_blocked: bool,
}

pub(super) struct ConnActivity {
    state: Mutex<State>,
}

/// Counts one request as in flight until its response body is finished or dropped.
pub(super) struct InFlight(Arc<ConnActivity>);

impl ConnActivity {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                in_flight: 0,
                idle_since: Instant::now(),
                write_blocked: false,
            }),
        })
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) fn request_started(self: &Arc<Self>) -> InFlight {
        self.with_state(|s| s.in_flight += 1);
        InFlight(self.clone())
    }

    fn set_write_blocked(&self, blocked: bool, now: Instant) {
        self.with_state(|s| {
            if s.write_blocked && !blocked && s.in_flight == 0 {
                // A tail that just finished flushing starts the idle time now, not when its body was dropped.
                s.idle_since = now;
            }
            s.write_blocked = blocked;
        });
    }

    fn should_close(&self, now: Instant, limits: ActivityLimits) -> bool {
        self.with_state(|s| {
            s.in_flight == 0 && !s.write_blocked && now.duration_since(s.idle_since) >= limits.idle
        })
    }

    /// Resolves once the connection has been idle for `limits.idle`.
    pub(super) async fn watch(&self, limits: ActivityLimits) {
        let mut tick = tokio::time::interval((limits.idle / 8).max(Duration::from_millis(10)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let now = tick.tick().await;
            if self.should_close(now, limits) {
                return;
            }
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.with_state(|s| {
            s.in_flight = s.in_flight.saturating_sub(1);
            if s.in_flight == 0 {
                s.idle_since = Instant::now();
            }
        });
    }
}

/// A response body that keeps its request in flight until it ends or is dropped.
pub(super) struct TrackedBody<B> {
    inner: B,
    _in_flight: InFlight,
}

impl<B> TrackedBody<B> {
    pub(super) fn new(inner: B, in_flight: InFlight) -> Self {
        Self {
            inner,
            _in_flight: in_flight,
        }
    }
}

impl<B: Body + Unpin> Body for TrackedBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// A request body that fails when the handler has waited `stall` for the next frame.
pub(super) struct StallGuardBody<B> {
    inner: B,
    stall: Duration,
    timer: Option<Pin<Box<Sleep>>>,
}

impl<B> StallGuardBody<B> {
    pub(super) fn new(inner: B, stall: Duration) -> Self {
        Self {
            inner,
            stall,
            timer: None,
        }
    }
}

impl<B> Body for StallGuardBody<B>
where
    B: Body + Unpin,
    B::Error: Into<axum::BoxError>,
{
    type Data = B::Data;
    type Error = axum::BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(frame) => {
                this.timer = None;
                Poll::Ready(frame.map(|r| r.map_err(Into::into)))
            }
            Poll::Pending => {
                let stall = this.stall;
                let timer = this
                    .timer
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(stall)));
                if timer.as_mut().poll(cx).is_ready() {
                    this.timer = None;
                    return Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "request body stalled",
                    )
                    .into())));
                }
                Poll::Pending
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Transport wrapper that records when writes are blocked by the client and when they move again (a queued tail).
pub(super) struct TrackedIo<T> {
    inner: T,
    activity: Arc<ConnActivity>,
}

impl<T> TrackedIo<T> {
    pub(super) fn new(inner: T, activity: Arc<ConnActivity>) -> Self {
        Self { inner, activity }
    }

    fn note_write<R>(&self, poll: &Poll<io::Result<R>>) {
        self.activity
            .set_write_blocked(poll.is_pending(), Instant::now());
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for TrackedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TrackedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.note_write(&poll);
        poll
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.note_write(&poll);
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_flush(cx);
        self.note_write(&poll);
        poll
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const LIMITS: ActivityLimits = ActivityLimits {
        idle: Duration::from_secs(30),
        body_stall: Duration::from_secs(60),
    };

    #[test]
    fn idle_counts_only_with_nothing_in_flight_and_nothing_left_to_flush() {
        let activity = ConnActivity::new();
        let start = Instant::now();
        assert!(!activity.should_close(start + Duration::from_secs(29), LIMITS));
        assert!(activity.should_close(start + Duration::from_secs(31), LIMITS));

        // A request in flight is never idle, however long it takes.
        let in_flight = activity.request_started();
        assert!(!activity.should_close(start + Duration::from_secs(3600), LIMITS));

        // Tail then idle: the body is dropped while its tail still flushes for 40 s; idle starts when the flush ends.
        activity.set_write_blocked(true, start);
        drop(in_flight);
        assert!(!activity.should_close(start + Duration::from_secs(3600), LIMITS));
        let flushed = start + Duration::from_secs(40);
        activity.set_write_blocked(false, flushed);
        assert!(!activity.should_close(flushed + Duration::from_secs(29), LIMITS));
        assert!(activity.should_close(flushed + Duration::from_secs(31), LIMITS));
    }
}
