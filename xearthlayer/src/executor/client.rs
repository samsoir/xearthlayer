//! DDS client abstraction for requesting tile generation.
//!
//! This module provides the [`DdsClient`] trait - the abstraction that the
//! demand lane's producer (FUSE) uses to request DDS tile generation (#296:
//! prefetch submits through `PrefetchLane`). Producers don't need to
//! know about the job executor internals, channels, or job scheduling.
//!
//! # Design
//!
//! The `DdsClient` trait follows the **Dependency Inversion Principle**:
//! - High-level modules (FUSE) depend on the abstraction (trait)
//! - Low-level modules (channel, executor) implement the abstraction
//! - Changes to the executor don't affect producers
//!
//! # Implementations
//!
//! - [`ChannelDdsClient`] - Production implementation using mpsc channels
//! - Mock implementations can be created for testing
//!
//! # Example
//!
//! ```ignore
//! use xearthlayer::executor::{DdsClient, DdsClientError};
//! use xearthlayer::runtime::{JobRequest, DdsResponse};
//!
//! async fn request_tile(client: &dyn DdsClient, tile: TileCoord) -> Result<Vec<u8>, DdsClientError> {
//!     let cancellation = CancellationToken::new();
//!     let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
//!     let rx = client.request_dds(tile, cancellation, deadline);
//!
//!     match rx.await {
//!         Ok(response) => Ok(response.data),
//!         Err(_) => Err(DdsClientError::ChannelClosed),
//!     }
//! }
//! ```

use crate::coord::TileCoord;
use crate::executor::Priority;
use crate::pinned_budget::PinnedTileBudget;
use crate::runtime::{DdsResponse, JobRequest, RequestOrigin};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Timeout for background send when the channel is full for ON_DEMAND requests.
const ON_DEMAND_SEND_TIMEOUT: Duration = Duration::from_millis(500);

// =============================================================================
// Error Types
// =============================================================================

/// Error when submitting a job request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdsClientError {
    /// Channel is full (backpressure).
    ///
    /// The executor is overwhelmed. Producers should either retry with
    /// backoff or return an error to callers.
    ChannelFull,

    /// Channel is closed (executor shutdown).
    ///
    /// The executor has been stopped. No more requests can be submitted.
    ChannelClosed,
}

impl fmt::Display for DdsClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DdsClientError::ChannelFull => write!(f, "request channel is full"),
            DdsClientError::ChannelClosed => write!(f, "executor has shut down"),
        }
    }
}

impl std::error::Error for DdsClientError {}

// =============================================================================
// DdsClient Trait
// =============================================================================

/// Trait for submitting DDS generation requests to the executor.
///
/// This is the only interface the demand lane's producer (FUSE) needs to know
/// about (prefetch submits through `PrefetchLane`, #296).
/// They don't know how jobs are scheduled, executed, or which resources are used.
///
/// # Thread Safety
///
/// Implementations must be `Send + Sync` to allow sharing across async tasks.
/// The trait is also `'static` to allow storage in long-lived structs.
///
/// # Example
///
/// ```ignore
/// struct FuseHandler {
///     client: Arc<dyn DdsClient>,
///     timeout: Duration,
/// }
///
/// impl FuseHandler {
///     async fn read_dds(&self, tile: TileCoord) -> Vec<u8> {
///         let cancellation = CancellationToken::new();
///         let deadline = tokio::time::Instant::now() + self.timeout;
///         let rx = self.client.request_dds(tile, cancellation.clone(), deadline);
///
///         match tokio::time::timeout_at(deadline, rx).await {
///             Ok(Ok(response)) => response.data,
///             _ => {
///                 cancellation.cancel();
///                 self.generate_placeholder()
///             }
///         }
///     }
/// }
/// ```
pub trait DdsClient: Send + Sync + 'static {
    /// Submits a job request (fire-and-forget).
    ///
    /// No response is sent back. There is no production caller.
    /// The request is queued and will be processed when resources allow.
    ///
    /// # Arguments
    ///
    /// * `request` - The job request to submit
    ///
    /// # Returns
    ///
    /// `Ok(())` if the request was queued, `Err` if the channel is full or closed.
    fn submit(&self, request: JobRequest) -> Result<(), DdsClientError>;

    /// Requests DDS generation and returns a response channel.
    ///
    /// This is the primary method for FUSE requests. It creates a request
    /// with a response channel and submits it, returning the receiver.
    ///
    /// # Arguments
    ///
    /// * `tile` - The tile coordinates to generate
    /// * `cancellation` - Token for timeout handling
    /// * `deadline` - When the caller stops waiting; the job hedges the
    ///   tile's stalled chunk downloads while it is ahead (#491)
    ///
    /// # Returns
    ///
    /// A oneshot receiver that will receive the DDS response when ready.
    /// If the channel is full/closed, an empty response will be sent.
    fn request_dds(
        &self,
        tile: TileCoord,
        cancellation: CancellationToken,
        deadline: tokio::time::Instant,
    ) -> oneshot::Receiver<DdsResponse>;

    /// Requests DDS generation with custom priority and origin.
    ///
    /// This method allows full control over the request parameters.
    ///
    /// # Arguments
    ///
    /// * `tile` - The tile coordinates to generate
    /// * `priority` - Scheduling priority
    /// * `origin` - Request origin for telemetry
    /// * `cancellation` - Token for timeout handling
    ///
    /// # Returns
    ///
    /// A oneshot receiver that will receive the DDS response when ready.
    fn request_dds_with_options(
        &self,
        tile: TileCoord,
        priority: Priority,
        origin: RequestOrigin,
        cancellation: CancellationToken,
    ) -> oneshot::Receiver<DdsResponse>;

    /// Checks if the client is still connected to the executor.
    ///
    /// Returns `false` if the executor has been shut down.
    fn is_connected(&self) -> bool;

    /// The pinned-tile budget the mount accounts against, if any.
    ///
    /// The filesystem pins and releases against the same budget the prefetch
    /// coordinator reads, and this client is the one object the mount already
    /// holds, so it carries the shared handle. `None` for clients with no mount.
    fn pinned_budget(&self) -> Option<Arc<PinnedTileBudget>> {
        None
    }
}

// =============================================================================
// Channel Implementation
// =============================================================================

/// DdsClient implementation using mpsc channel.
///
/// This is the production implementation that sends requests to the
/// executor daemon via a bounded mpsc channel.
///
/// # Backpressure
///
/// When the channel is full, `submit` returns `DdsClientError::ChannelFull`.
/// For `request_dds`, a placeholder response is sent immediately.
///
/// # Example
///
/// ```ignore
/// let (tx, rx) = mpsc::channel(1000);
/// let client = ChannelDdsClient::new(tx);
///
/// // Use with FUSE handler
/// let fuse = FuseHandler::new(Arc::new(client));
/// ```
pub struct ChannelDdsClient {
    /// Channel sender for requests.
    tx: mpsc::Sender<JobRequest>,

    /// Pinned-tile budget measuring FUSE demand (#246).
    ///
    /// Shared with the FUSE filesystem, which pins and releases against it.
    /// Absent for a client with no mount (tests).
    pinned_budget: Option<Arc<PinnedTileBudget>>,
}

impl ChannelDdsClient {
    /// Creates a new channel client.
    ///
    /// # Arguments
    ///
    /// * `tx` - The channel sender for submitting requests
    pub fn new(tx: mpsc::Sender<JobRequest>) -> Self {
        Self {
            tx,
            pinned_budget: None,
        }
    }

    /// Attaches the pinned-tile budget shared with the FUSE filesystem (#246).
    pub fn with_pinned_budget(mut self, budget: Arc<PinnedTileBudget>) -> Self {
        self.pinned_budget = Some(budget);
        self
    }
}

/// What a request refused by the channel gets, decided by
/// [`when_refused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// Answered empty at once: its caller asks again if it still wants the
    /// tile.
    AnswerEmpty,
    /// Waits for room on the channel, up to [`ON_DEMAND_SEND_TIMEOUT`].
    WaitForRoom,
}

/// What a request the channel refused gets: an ON_DEMAND request waits for
/// room on a full channel, because its FUSE caller is already waiting on
/// the answer; any other request, and any request on a closed channel, is
/// answered empty at once.
fn when_refused(priority: Priority, channel_full: bool) -> Refused {
    if channel_full && priority >= Priority::ON_DEMAND {
        Refused::WaitForRoom
    } else {
        Refused::AnswerEmpty
    }
}

/// How a wait for room on the channel ended, by [`send_within`].
#[derive(Debug)]
enum Sent {
    /// The request is on the channel.
    Queued,
    /// The channel closed during the wait; the request is handed back.
    Closed(JobRequest),
    /// No room within the limit. The request was dropped with the send, so
    /// its caller sees its response channel closed and handles it as a
    /// timeout.
    TimedOut,
}

/// Sends `request`, waiting up to `limit` for room on the channel.
async fn send_within(
    sender: &mpsc::Sender<JobRequest>,
    request: JobRequest,
    limit: Duration,
) -> Sent {
    match tokio::time::timeout(limit, sender.send(request)).await {
        Ok(Ok(())) => Sent::Queued,
        Ok(Err(send_err)) => Sent::Closed(send_err.0),
        Err(_timeout) => Sent::TimedOut,
    }
}

/// Answers a request nobody will work on with an empty response.
fn answer_empty(request: JobRequest) {
    if let Some(response_tx) = request.response_tx {
        let _ = response_tx.send(DdsResponse::empty(Duration::ZERO));
    }
}

impl ChannelDdsClient {
    /// Sends a request whose caller awaits its response channel. An
    /// ON_DEMAND request waits up to [`ON_DEMAND_SEND_TIMEOUT`] for room on
    /// a full channel; any other is answered empty at once.
    fn send_awaited(&self, request: JobRequest) {
        let priority = request.priority;
        // Try non-blocking send first (fast path)
        let (req, channel_full) = match self.tx.try_send(request) {
            Ok(()) => return,
            Err(mpsc::error::TrySendError::Full(req)) => (req, true),
            Err(mpsc::error::TrySendError::Closed(req)) => (req, false),
        };

        match when_refused(priority, channel_full) {
            Refused::AnswerEmpty => answer_empty(req),
            Refused::WaitForRoom => {
                // The FUSE caller is already waiting on the oneshot rx, so
                // the wait is transparent to it, and bounded by the limit.
                let sender = self.tx.clone();
                let tile_debug = format!("{:?}", req.tile);
                tokio::spawn(async move {
                    match send_within(&sender, req, ON_DEMAND_SEND_TIMEOUT).await {
                        Sent::Queued => {}
                        Sent::Closed(req) => answer_empty(req),
                        Sent::TimedOut => {
                            tracing::warn!(
                                tile = %tile_debug,
                                "ON_DEMAND request timed out waiting for executor channel"
                            );
                        }
                    }
                });
            }
        }
    }
}

impl DdsClient for ChannelDdsClient {
    fn submit(&self, request: JobRequest) -> Result<(), DdsClientError> {
        self.tx.try_send(request).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => DdsClientError::ChannelFull,
            mpsc::error::TrySendError::Closed(_) => DdsClientError::ChannelClosed,
        })
    }

    fn request_dds(
        &self,
        tile: TileCoord,
        cancellation: CancellationToken,
        deadline: tokio::time::Instant,
    ) -> oneshot::Receiver<DdsResponse> {
        let (request, rx) = JobRequest::fuse(tile, cancellation);
        self.send_awaited(request.with_deadline(deadline));
        rx
    }

    fn request_dds_with_options(
        &self,
        tile: TileCoord,
        priority: Priority,
        origin: RequestOrigin,
        cancellation: CancellationToken,
    ) -> oneshot::Receiver<DdsResponse> {
        let (tx, rx) = oneshot::channel();

        let request = JobRequest {
            tile,
            priority,
            cancellation,
            response_tx: Some(tx),
            origin,
            created: Instant::now(),
            deadline: None,
        };

        self.send_awaited(request);
        rx
    }

    fn is_connected(&self) -> bool {
        !self.tx.is_closed()
    }

    fn pinned_budget(&self) -> Option<Arc<PinnedTileBudget>> {
        self.pinned_budget.as_ref().map(Arc::clone)
    }
}

impl fmt::Debug for ChannelDdsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelDdsClient")
            .field("is_connected", &self.is_connected())
            .finish()
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A deadline ten seconds out, like the FUSE handler's.
    fn soon() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(10)
    }

    fn test_tile() -> TileCoord {
        TileCoord {
            row: 100,
            col: 200,
            zoom: 14,
        }
    }

    #[test]
    fn test_error_display() {
        assert_eq!(
            format!("{}", DdsClientError::ChannelFull),
            "request channel is full"
        );
        assert_eq!(
            format!("{}", DdsClientError::ChannelClosed),
            "executor has shut down"
        );
    }

    #[tokio::test]
    async fn test_channel_client_submit_success() {
        let (tx, mut rx) = mpsc::channel(10);
        let client = ChannelDdsClient::new(tx);

        let request = JobRequest::prefetch(test_tile());
        assert!(client.submit(request).is_ok());

        // The request is on the channel when submit returns.
        let received = rx.try_recv().unwrap();
        assert_eq!(received.tile, test_tile());
        assert_eq!(received.origin, RequestOrigin::Prefetch);
    }

    #[tokio::test]
    async fn test_channel_client_submit_full() {
        let (tx, _rx) = mpsc::channel(1);
        let client = ChannelDdsClient::new(tx);

        // Fill the channel
        let request1 = JobRequest::prefetch(test_tile());
        assert!(client.submit(request1).is_ok());

        // Next should fail with ChannelFull
        let request2 = JobRequest::prefetch(test_tile());
        assert_eq!(client.submit(request2), Err(DdsClientError::ChannelFull));
    }

    #[tokio::test]
    async fn test_channel_client_submit_closed() {
        let (tx, rx) = mpsc::channel(10);
        let client = ChannelDdsClient::new(tx);

        // Drop receiver to close channel
        drop(rx);

        let request = JobRequest::prefetch(test_tile());
        assert_eq!(client.submit(request), Err(DdsClientError::ChannelClosed));
    }

    #[tokio::test]
    async fn test_channel_client_request_dds() {
        let (tx, mut rx) = mpsc::channel(10);
        let client = ChannelDdsClient::new(tx);

        let deadline = soon();
        let response_rx = client.request_dds(test_tile(), CancellationToken::new(), deadline);

        // The request is on the channel when request_dds returns.
        let received = rx.try_recv().unwrap();
        assert_eq!(received.tile, test_tile());
        assert_eq!(
            received.deadline,
            Some(deadline),
            "#491: the job hedges by it"
        );
        assert_eq!(received.origin, RequestOrigin::Fuse);
        assert_eq!(received.priority, Priority::ON_DEMAND);
        assert!(received.response_tx.is_some());

        // Send a response
        let response = DdsResponse::cache_hit(vec![1, 2, 3].into(), Duration::from_millis(10));
        received.response_tx.unwrap().send(response).unwrap();

        // Verify response was received
        let received_response = response_rx.await.unwrap();
        assert_eq!(received_response.data, vec![1, 2, 3]);
        assert!(received_response.cache_hit);
    }

    #[tokio::test]
    async fn test_channel_client_request_dds_with_options() {
        let (tx, mut rx) = mpsc::channel(10);
        let client = ChannelDdsClient::new(tx);

        let _response_rx = client.request_dds_with_options(
            test_tile(),
            Priority::PREFETCH,
            RequestOrigin::Prewarm,
            CancellationToken::new(),
        );

        let received = rx.try_recv().unwrap();
        assert_eq!(received.priority, Priority::PREFETCH);
        assert_eq!(received.origin, RequestOrigin::Prewarm);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_channel_client_request_dds_channel_full_on_demand_waits() {
        let (tx, _rx) = mpsc::channel(1);
        let client = ChannelDdsClient::new(tx);

        // Fill the channel with a prefetch request
        client.submit(JobRequest::prefetch(test_tile())).unwrap();

        // ON_DEMAND request on full channel spawns background task that waits
        // up to 500ms. Since we never drain the channel, the background task
        // times out and drops the request (including response_tx). The oneshot
        // receiver then gets RecvError.
        let response_rx = client.request_dds(test_tile(), CancellationToken::new(), soon());

        // Wait for the background send to time out (500ms + margin)
        let result = tokio::time::timeout(Duration::from_secs(2), response_rx).await;
        match result {
            Ok(Err(_recv_error)) => {} // Expected: response_tx dropped on timeout
            Ok(Ok(response)) => {
                // Also acceptable if somehow an empty response arrives
                assert!(!response.has_data());
            }
            Err(_timeout) => panic!("Test timed out waiting for background send to complete"),
        }
    }

    #[tokio::test]
    async fn test_channel_client_is_connected() {
        let (tx, rx) = mpsc::channel::<JobRequest>(10);
        let client = ChannelDdsClient::new(tx);

        assert!(client.is_connected());

        drop(rx);

        assert!(!client.is_connected());
    }

    #[test]
    fn test_channel_client_debug() {
        let (tx, _rx) = mpsc::channel::<JobRequest>(10);
        let client = ChannelDdsClient::new(tx);

        let debug = format!("{:?}", client);
        assert!(debug.contains("ChannelDdsClient"));
        assert!(debug.contains("is_connected"));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_fuse_request_retries_on_channel_full() {
        // Channel capacity of 1
        let (tx, mut rx) = mpsc::channel(1);
        let client = ChannelDdsClient::new(tx);

        // Fill the channel
        client.submit(JobRequest::prefetch(test_tile())).unwrap();

        // ON_DEMAND request with full channel — should NOT immediately fail.
        // Instead it spawns a background task that waits for capacity.
        let response_rx = client.request_dds(test_tile(), CancellationToken::new(), soon());

        // Drain the channel to make room for the background send
        let _first = rx.recv().await.unwrap();

        // The background send should now succeed
        let received = rx.recv().await.unwrap();
        assert_eq!(received.priority, Priority::ON_DEMAND);
        assert!(received.response_tx.is_some());

        // Send a response back
        let response = DdsResponse::cache_hit(vec![42].into(), Duration::from_millis(5));
        received.response_tx.unwrap().send(response).unwrap();

        // FUSE caller receives the response
        let result = response_rx.await.unwrap();
        assert_eq!(result.data, vec![42]);
    }

    /// #246: the filesystem pins against the budget and prefetch reads it. If
    /// the two ever hold separate budgets, both halves still compile and both
    /// report plausible numbers, so nothing fails except the throttle. This is
    /// what says they are the same object.
    #[test]
    fn pinning_is_visible_through_the_clients_budget() {
        let budget = Arc::new(PinnedTileBudget::with_ceiling(1000));
        let (tx, _rx) = mpsc::channel::<JobRequest>(10);
        let client = ChannelDdsClient::new(tx).with_pinned_budget(Arc::clone(&budget));

        let held = client.pinned_budget().expect("budget attached");
        assert_eq!(held.fraction(), 0.0, "idle mount, no pressure");

        // Stands in for the filesystem materialising tiles for open handles.
        budget.pin(500);

        assert_eq!(held.fraction(), 0.5);
    }

    /// The mount recovers the budget from the client, because the client is
    /// created first. A `pinned_budget()` that cloned the value instead of the
    /// handle would leave the filesystem pinning into an orphan.
    #[test]
    fn the_budget_recovered_from_the_client_is_the_same_object() {
        let budget = Arc::new(PinnedTileBudget::with_ceiling(1000));
        let (tx, _rx) = mpsc::channel::<JobRequest>(10);
        let client = ChannelDdsClient::new(tx).with_pinned_budget(Arc::clone(&budget));

        let recovered = client
            .pinned_budget()
            .expect("a client given a budget must hand it back");
        recovered.pin(1000);

        assert_eq!(
            budget.fraction(),
            1.0,
            "pinning through the recovered handle must be visible to the client"
        );
    }

    #[test]
    fn a_client_with_no_mount_has_no_budget() {
        let (tx, _rx) = mpsc::channel::<JobRequest>(10);
        let client = ChannelDdsClient::new(tx);

        assert!(client.pinned_budget().is_none());
    }

    #[test]
    fn a_full_channel_answers_or_waits_by_priority() {
        assert_eq!(
            when_refused(Priority::ON_DEMAND, true),
            Refused::WaitForRoom
        );
        assert_eq!(when_refused(Priority::PREFETCH, true), Refused::AnswerEmpty);
        assert_eq!(
            when_refused(Priority::HOUSEKEEPING, true),
            Refused::AnswerEmpty
        );
        assert_eq!(
            when_refused(Priority::ON_DEMAND, false),
            Refused::AnswerEmpty,
            "a closed channel never has room"
        );
        assert_eq!(
            when_refused(Priority::PREFETCH, false),
            Refused::AnswerEmpty
        );
    }

    #[test]
    fn a_refused_request_that_does_not_wait_is_answered_empty_at_once() {
        let (tx, _rx) = mpsc::channel(1);
        let client = ChannelDdsClient::new(tx);
        client.submit(JobRequest::prefetch(test_tile())).unwrap();
        let mut response = client.request_dds_with_options(
            test_tile(),
            Priority::PREFETCH,
            RequestOrigin::Prewarm,
            CancellationToken::new(),
        );
        assert!(!response.try_recv().expect("answered at once").has_data());

        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let client = ChannelDdsClient::new(tx);
        let mut response = client.request_dds(test_tile(), CancellationToken::new(), soon());
        assert!(!response.try_recv().expect("answered at once").has_data());
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_room_gives_up_after_its_limit() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(JobRequest::prefetch(test_tile())).unwrap();
        let (request, mut response) = JobRequest::fuse(test_tile(), CancellationToken::new());

        let mut wait = std::pin::pin!(send_within(&tx, request, ON_DEMAND_SEND_TIMEOUT));
        assert!(futures::poll!(&mut wait).is_pending());
        tokio::time::advance(ON_DEMAND_SEND_TIMEOUT - Duration::from_millis(1)).await;
        assert!(
            futures::poll!(&mut wait).is_pending(),
            "still within its limit"
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(
            futures::poll!(&mut wait),
            std::task::Poll::Ready(Sent::TimedOut)
        ));
        assert!(
            matches!(
                response.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ),
            "the request is dropped: its caller sees the channel closed"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_room_hands_back_a_request_whose_channel_closed() {
        let (tx, rx) = mpsc::channel(1);
        tx.try_send(JobRequest::prefetch(test_tile())).unwrap();
        let (request, _response) = JobRequest::fuse(test_tile(), CancellationToken::new());

        let mut wait = std::pin::pin!(send_within(&tx, request, ON_DEMAND_SEND_TIMEOUT));
        assert!(futures::poll!(&mut wait).is_pending());
        drop(rx);
        let std::task::Poll::Ready(Sent::Closed(request)) = futures::poll!(&mut wait) else {
            panic!("a closed channel hands the request back");
        };
        assert!(
            request.response_tx.is_some(),
            "so its caller can be answered"
        );
    }
}
