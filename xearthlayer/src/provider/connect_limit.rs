//! A bound on the imagery client's connections being opened at once (#353).
//!
//! The executor's HTTP permits bound requests, not sockets. reqwest's pool
//! (hyper-util's legacy client) answers a request by racing a checkout of an
//! idle connection against opening a new one; when the checkout wins, the
//! connect it had started goes on in a background task, to be pooled when it
//! completes. No permit covers those background connects. While connects are
//! quick there are few of them, but once a router answers new connections
//! late they pile up, the router slows further and the pile grows: a flight in
//! #353 reached 26,790 sockets in SYN-SENT in four seconds with 256 permits per
//! lane, and the house lost its internet.
//!
//! [`ConnectLimitLayer`] wraps the connector, so every connect, foreground or
//! background, holds one of a fixed set of permits from before its socket is
//! opened until it is established or has failed. The permit is taken inside the
//! call's future, never in `poll_ready`, so reqwest's `connect_timeout`, which
//! wraps the call, covers the wait as well as the connect: a background connect
//! queued behind a burst gives up rather than opening a socket long after
//! anyone wanted it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::Semaphore;
use tower::{Layer, Service};

/// The error type reqwest's connector layers use.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Limits how many connections the wrapped connector opens at once.
#[derive(Clone, Debug)]
pub struct ConnectLimitLayer {
    permits: Arc<Semaphore>,
}

impl ConnectLimitLayer {
    /// At most `limit` connections opening at once, never fewer than one.
    pub fn new(limit: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(limit.max(1))),
        }
    }

    #[cfg(test)]
    fn available(&self) -> usize {
        self.permits.available_permits()
    }
}

impl<S> Layer<S> for ConnectLimitLayer {
    type Service = ConnectLimit<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ConnectLimit {
            inner,
            permits: Arc::clone(&self.permits),
        }
    }
}

/// A connector whose connects share the permits of its [`ConnectLimitLayer`].
#[derive(Clone, Debug)]
pub struct ConnectLimit<S> {
    inner: S,
    permits: Arc<Semaphore>,
}

impl<S, R> Service<R> for ConnectLimit<S>
where
    S: Service<R> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Into<BoxError>,
    R: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, request: R) -> Self::Future {
        // The service that was polled ready makes the call; its clone stays.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let permits = Arc::clone(&self.permits);
        Box::pin(async move {
            let permit = permits.acquire_owned().await?;
            // A tuple drops its fields in order: a connect given up on (by the
            // connect timeout, or a dropped request) closes its socket before
            // its permit lets the next connect open one.
            let mut connect = (Box::pin(inner.call(request)), permit);
            (&mut connect.0).await.map_err(Into::into)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A connector that counts the connects in progress and takes `delay`.
    #[derive(Clone)]
    struct Counting {
        current: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        delay: Duration,
        fail: bool,
    }

    impl Counting {
        fn new(delay: Duration) -> Self {
            Self {
                current: Arc::new(AtomicUsize::new(0)),
                peak: Arc::new(AtomicUsize::new(0)),
                delay,
                fail: false,
            }
        }
    }

    impl Service<()> for Counting {
        type Response = ();
        type Error = BoxError;
        type Future = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: ()) -> Self::Future {
            let this = self.clone();
            Box::pin(async move {
                let now = this.current.fetch_add(1, Ordering::SeqCst) + 1;
                this.peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(this.delay).await;
                this.current.fetch_sub(1, Ordering::SeqCst);
                if this.fail {
                    Err("refused".into())
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn no_more_than_the_limit_connect_at_once() {
        let inner = Counting::new(Duration::from_millis(20));
        let layer = ConnectLimitLayer::new(3);
        let calls: Vec<_> = (0..10)
            .map(|_| {
                let mut service = layer.layer(inner.clone());
                tokio::spawn(async move { service.call(()).await })
            })
            .collect();
        for call in calls {
            assert!(call.await.unwrap().is_ok());
        }
        assert_eq!(inner.peak.load(Ordering::SeqCst), 3);
        assert_eq!(layer.available(), 3, "every permit is back");
    }

    #[tokio::test]
    async fn the_wait_for_a_permit_is_inside_the_call() {
        // A timeout around the call, as reqwest's connect_timeout is, must
        // cover a connect queued behind others.
        let layer = ConnectLimitLayer::new(1);
        let mut busy = layer.layer(Counting::new(Duration::from_secs(60)));
        let holder = tokio::spawn(async move { busy.call(()).await });
        tokio::task::yield_now().await;
        while layer.available() > 0 {
            tokio::task::yield_now().await;
        }

        let mut queued = layer.layer(Counting::new(Duration::ZERO));
        let ready = std::future::poll_fn(|cx| queued.poll_ready(cx)).await;
        assert!(ready.is_ok(), "poll_ready never waits for a permit");
        let waited = tokio::time::timeout(Duration::from_millis(50), queued.call(())).await;
        assert!(waited.is_err(), "the queued connect timed out waiting");
        holder.abort();
    }

    #[tokio::test]
    async fn a_failed_or_dropped_connect_returns_its_permit() {
        let layer = ConnectLimitLayer::new(2);
        let mut refused = Counting::new(Duration::ZERO);
        refused.fail = true;
        assert!(layer.layer(refused).call(()).await.is_err());
        assert_eq!(layer.available(), 2);

        let mut slow = layer.layer(Counting::new(Duration::from_secs(60)));
        let dropped = tokio::time::timeout(Duration::from_millis(10), slow.call(())).await;
        assert!(dropped.is_err());
        assert_eq!(layer.available(), 2);
    }

    #[test]
    fn a_limit_of_zero_still_lets_one_connect() {
        assert_eq!(ConnectLimitLayer::new(0).available(), 1);
    }
}
