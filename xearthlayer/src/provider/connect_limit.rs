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
    use futures::poll;
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    type Ends = Arc<Mutex<Vec<Option<oneshot::Sender<Result<(), BoxError>>>>>>;

    /// A connector whose connects end when the test says: each call is
    /// counted at once, and its future waits on an end the test holds.
    #[derive(Clone, Default)]
    struct Controlled {
        ends: Ends,
    }

    impl Controlled {
        /// Connects the layer let start.
        fn calls(&self) -> usize {
            self.ends.lock().unwrap().len()
        }

        /// Ends connect `n` with `result`.
        fn end(&self, n: usize, result: Result<(), BoxError>) {
            let end = self.ends.lock().unwrap()[n].take().expect("ended once");
            let _ = end.send(result);
        }
    }

    impl Service<()> for Controlled {
        type Response = ();
        type Error = BoxError;
        type Future = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: ()) -> Self::Future {
            let (end, ended) = oneshot::channel();
            self.ends.lock().unwrap().push(Some(end));
            Box::pin(async move { ended.await.unwrap_or_else(|_| Err("never ended".into())) })
        }
    }

    /// A connector whose connect never ends, and which records how many
    /// permits were free when its connect (its socket) was dropped.
    #[derive(Clone)]
    struct RecordsItsDrop {
        layer: ConnectLimitLayer,
        free_at_drop: Arc<Mutex<Option<usize>>>,
    }

    struct Socket(RecordsItsDrop);

    impl Drop for Socket {
        fn drop(&mut self) {
            *self.0.free_at_drop.lock().unwrap() = Some(self.0.layer.available());
        }
    }

    impl Service<()> for RecordsItsDrop {
        type Response = ();
        type Error = BoxError;
        type Future = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: ()) -> Self::Future {
            let socket = Socket(self.clone());
            Box::pin(async move {
                let _socket = socket;
                std::future::pending::<()>().await;
                Ok(())
            })
        }
    }

    #[tokio::test]
    async fn a_connect_past_the_limit_is_not_started_until_a_permit_frees() {
        let inner = Controlled::default();
        let layer = ConnectLimitLayer::new(2);
        let mut a = layer.layer(inner.clone()).call(());
        let mut b = layer.layer(inner.clone()).call(());
        let mut c = layer.layer(inner.clone()).call(());
        assert!(poll!(&mut a).is_pending());
        assert!(poll!(&mut b).is_pending());
        assert!(poll!(&mut c).is_pending());
        assert_eq!(inner.calls(), 2, "the third connect waits for a permit");

        inner.end(0, Ok(()));
        assert!(matches!(poll!(&mut a), Poll::Ready(Ok(()))));
        assert!(poll!(&mut c).is_pending(), "c's connect is in progress");
        assert_eq!(inner.calls(), 3, "a's permit started c's connect");
        assert_eq!(layer.available(), 0);

        inner.end(1, Ok(()));
        inner.end(2, Ok(()));
        assert!(matches!(poll!(&mut b), Poll::Ready(Ok(()))));
        assert!(matches!(poll!(&mut c), Poll::Ready(Ok(()))));
        assert_eq!(layer.available(), 2, "every permit is back");
    }

    #[tokio::test]
    async fn poll_ready_never_waits_and_the_permit_wait_is_inside_the_call() {
        // A timeout around the call, as reqwest's connect_timeout is, must
        // cover a connect queued behind others.
        let inner = Controlled::default();
        let layer = ConnectLimitLayer::new(1);
        let mut holder = layer.layer(inner.clone()).call(());
        assert!(poll!(&mut holder).is_pending());
        assert_eq!(layer.available(), 0);

        let mut queued = layer.layer(inner.clone());
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            matches!(queued.poll_ready(&mut cx), Poll::Ready(Ok(()))),
            "poll_ready never waits for a permit"
        );
        let mut call = queued.call(());
        assert!(
            poll!(&mut call).is_pending(),
            "the call waits for the permit"
        );
        assert_eq!(inner.calls(), 1, "and starts no connect while it waits");
        drop(call); // what a connect timeout does to it
        assert_eq!(layer.available(), 0, "the holder still holds its permit");
    }

    #[tokio::test]
    async fn a_failed_or_dropped_connect_returns_its_permit_after_its_socket() {
        let inner = Controlled::default();
        let layer = ConnectLimitLayer::new(2);
        let mut refused = layer.layer(inner.clone()).call(());
        assert!(poll!(&mut refused).is_pending());
        inner.end(0, Err("refused".into()));
        assert!(refused.await.is_err());
        assert_eq!(layer.available(), 2, "a failed connect returns its permit");

        let free_at_drop = Arc::new(Mutex::new(None));
        let mut slow = layer
            .layer(RecordsItsDrop {
                layer: layer.clone(),
                free_at_drop: Arc::clone(&free_at_drop),
            })
            .call(());
        assert!(poll!(&mut slow).is_pending());
        drop(slow); // given up on: the connect timeout or a dropped request
        assert_eq!(
            *free_at_drop.lock().unwrap(),
            Some(1),
            "the socket is closed while its permit is still held"
        );
        assert_eq!(layer.available(), 2, "a dropped connect returns its permit");
    }

    #[tokio::test]
    async fn clones_of_a_layer_share_one_set_of_permits() {
        // The factory hands every kind of connection a clone of its layer.
        let inner = Controlled::default();
        let layer = ConnectLimitLayer::new(3);
        let mut held = layer.clone().layer(inner.clone()).call(());
        assert!(poll!(&mut held).is_pending());
        assert_eq!(layer.available(), 2);
        assert_eq!(layer.clone().available(), 2);
    }

    #[test]
    fn a_limit_of_zero_still_lets_one_connect() {
        assert_eq!(ConnectLimitLayer::new(0).available(), 1);
    }
}
