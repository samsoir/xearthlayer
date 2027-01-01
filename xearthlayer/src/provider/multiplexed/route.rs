//! Per-host routing for the multiplexed imagery client.
//!
//! A host starts in `Probing`: its first request goes alone on a client that
//! offers HTTP/2 and HTTP/1.1, and the host's other requests wait for the
//! answer, so a cold burst never opens a socket per request before anyone
//! knows the host speaks HTTP/2 (the race behind #353). The answer moves the
//! host to `Http1` (one shared client, #503's limits) or `Http2` (a few
//! multiplexed connections, each exactly one socket). Every connection is
//! opened in [`HostRoute::lease`]; [`HostRoute::report`] only records what a
//! request learned, so opening a connection can fail only where a request is
//! there to carry the error.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::provider::ProviderError;

/// Failed requests in a row, with no answer between, that retire a connection.
pub(crate) const FAILURES_TO_RETIRE: u32 = 3;
/// Retirements in a row on a host, with no answer between, that send it back to probing.
pub(crate) const RETIREMENTS_TO_REPROBE: u32 = 3;
/// Fallbacks from HTTP/2 in a session after which the host stays on HTTP/1.1.
pub(crate) const FALLBACKS_TO_PIN: u32 = 2;

/// The protocol a response came back on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Http1,
    Http2,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Protocol::Http1 => "HTTP/1.1",
            Protocol::Http2 => "HTTP/2",
        })
    }
}

/// The kind of connection a route asks its factory for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionKind {
    /// Offers HTTP/2 and HTTP/1.1, and carries the host's first request.
    Probe,
    /// HTTP/1.1 only, shared by every request to the host.
    Http1,
    /// HTTP/2 only: exactly one socket.
    Http2,
}

/// How many requests one HTTP/2 connection carries and how many a host may have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteLimits {
    pub streams_per_connection: usize,
    pub max_connections: usize,
}

/// What a request learned about its connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A response arrived, whatever its status: the connection works.
    Answered(Protocol),
    /// A transport error or timeout: no response.
    Failed,
}

/// A change to a host's route, for the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteChange {
    Decided(Protocol),
    Retired,
    Reprobing,
    Pinned,
}

pub(crate) struct HostRoute<C> {
    limits: RouteLimits,
    state: Mutex<State<C>>,
    changed: Notify,
}

struct State<C> {
    mode: Mode<C>,
    fallbacks: u32,
    next_slot_id: u64,
}

enum Mode<C> {
    /// `probing` is true while the host's probe is in flight.
    Probing { probing: bool },
    /// `None` until the next lease opens it.
    Http1 { conn: Option<Arc<C>> },
    Http2 {
        slots: Vec<Slot<C>>,
        retirements_in_a_row: u32,
    },
}

struct Slot<C> {
    id: u64,
    conn: Arc<C>,
    in_flight: Arc<AtomicUsize>,
    failures_in_a_row: u32,
    /// Set by the first report on this connection: until then it is opening.
    /// Only replacement reads it: a retired slot waits while a live one opens.
    connected: bool,
    /// Replaced by a fresh connection on the next lease.
    retired: bool,
}

impl<C> Slot<C> {
    fn open<F>(next_slot_id: &mut u64, open: &F) -> Result<Self, ProviderError>
    where
        F: Fn(ConnectionKind) -> Result<Arc<C>, ProviderError>,
    {
        let id = *next_slot_id;
        *next_slot_id += 1;
        Ok(Self {
            id,
            conn: open(ConnectionKind::Http2)?,
            in_flight: Arc::new(AtomicUsize::new(0)),
            failures_in_a_row: 0,
            connected: false,
            retired: false,
        })
    }

    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    fn lease(&self) -> Lease<C> {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        Lease {
            conn: Arc::clone(&self.conn),
            ticket: Ticket::Http2 { slot_id: self.id },
            in_flight: Some(Arc::clone(&self.in_flight)),
            probe: None,
        }
    }
}

enum Ticket {
    Probe,
    Http1,
    Http2 { slot_id: u64 },
}

/// One request's place on a connection. Dropping it releases the place,
/// so a cancelled request never leaves its connection looking busy.
pub(crate) struct Lease<C> {
    conn: Arc<C>,
    ticket: Ticket,
    in_flight: Option<Arc<AtomicUsize>>,
    /// The route, while this lease is an unreported probe: dropping it
    /// unreported hands the probe to the next request.
    probe: Option<Arc<HostRoute<C>>>,
}

impl<C> Lease<C> {
    pub(crate) fn connection(&self) -> &C {
        &self.conn
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> ConnectionKind {
        match self.ticket {
            Ticket::Probe => ConnectionKind::Probe,
            Ticket::Http1 => ConnectionKind::Http1,
            Ticket::Http2 { .. } => ConnectionKind::Http2,
        }
    }
}

impl<C> Drop for Lease<C> {
    fn drop(&mut self) {
        if let Some(in_flight) = &self.in_flight {
            in_flight.fetch_sub(1, Ordering::AcqRel);
        }
        if let Some(route) = self.probe.take() {
            route.abandon_probe();
        }
    }
}

impl<C> HostRoute<C> {
    pub(crate) fn new(limits: RouteLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(State {
                mode: Mode::Probing { probing: false },
                fallbacks: 0,
                next_slot_id: 0,
            }),
            changed: Notify::new(),
        })
    }

    /// The protocol this host was found to speak, `None` while probing.
    pub(crate) fn protocol(&self) -> Option<Protocol> {
        match self.state.lock().unwrap().mode {
            Mode::Probing { .. } => None,
            Mode::Http1 { .. } => Some(Protocol::Http1),
            Mode::Http2 { .. } => Some(Protocol::Http2),
        }
    }

    /// A place on a connection for one request, opening the connection when
    /// the route needs one. Waits only while the host's probe is in flight.
    pub(crate) async fn lease<F>(self: &Arc<Self>, open: F) -> Result<Lease<C>, ProviderError>
    where
        F: Fn(ConnectionKind) -> Result<Arc<C>, ProviderError>,
    {
        loop {
            // Registered before the state is read, so a report between the
            // read and the wait still wakes this request.
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                if let Some(lease) = self.try_lease(&mut state, &open)? {
                    return Ok(lease);
                }
            }
            notified.await;
        }
    }

    fn try_lease<F>(
        self: &Arc<Self>,
        state: &mut State<C>,
        open: &F,
    ) -> Result<Option<Lease<C>>, ProviderError>
    where
        F: Fn(ConnectionKind) -> Result<Arc<C>, ProviderError>,
    {
        let State {
            mode, next_slot_id, ..
        } = state;
        match mode {
            Mode::Probing { probing: true } => Ok(None),
            Mode::Probing { probing } => {
                let conn = open(ConnectionKind::Probe)?;
                *probing = true;
                Ok(Some(Lease {
                    conn,
                    ticket: Ticket::Probe,
                    in_flight: None,
                    probe: Some(Arc::clone(self)),
                }))
            }
            Mode::Http1 { conn } => {
                let conn = match conn {
                    Some(conn) => Arc::clone(conn),
                    None => {
                        let opened = open(ConnectionKind::Http1)?;
                        *conn = Some(Arc::clone(&opened));
                        opened
                    }
                };
                Ok(Some(Lease {
                    conn,
                    ticket: Ticket::Http1,
                    in_flight: None,
                    probe: None,
                }))
            }
            Mode::Http2 { slots, .. } => {
                Self::lease_http2(slots, next_slot_id, self.limits, open).map(Some)
            }
        }
    }

    fn lease_http2<F>(
        slots: &mut Vec<Slot<C>>,
        next_slot_id: &mut u64,
        limits: RouteLimits,
        open: &F,
    ) -> Result<Lease<C>, ProviderError>
    where
        F: Fn(ConnectionKind) -> Result<Arc<C>, ProviderError>,
    {
        // A retired connection is replaced by one fresh connection, and only
        // while no live connection is still opening: replacements go one at a
        // time, so a host failing its connections is not hammered with
        // reconnects. Requests already on the retired one keep their own
        // handle to it. Growth, below, is not held back by a connection still
        // opening, only by load: another connection opens once every live one
        // has a full load, so a burst spreads as it fills them.
        let mut replaced = false;
        if !slots.iter().any(|slot| !slot.retired && !slot.connected) {
            if let Some(slot) = slots.iter_mut().find(|slot| slot.retired) {
                *slot = Slot::open(next_slot_id, open)?;
                replaced = true;
            }
        }
        if !replaced && Self::should_grow(slots, limits) {
            slots.push(Slot::open(next_slot_id, open)?);
        }
        let slot = slots
            .iter()
            .filter(|slot| !slot.retired)
            .min_by_key(|slot| slot.in_flight())
            .expect(
                "when every slot is retired none is opening, so one was replaced; \
                 otherwise a live slot exists",
            );
        Ok(slot.lease())
    }

    /// A new connection opens (besides replacing a retired one) when every
    /// live connection, still opening or connected, already carries a full
    /// connection's requests, and the host is below the cap (retired slots
    /// count, as they are replaced in place). A connection still opening must
    /// not absorb a whole burst: under real round trips, waiting on slow
    /// handshakes left 1,536 requests in flight on 4 connections, at 43% of
    /// HTTP/1.1's throughput. A connect is still never started per request:
    /// at most one per `streams_per_connection` requests, bounded by the cap
    /// and by #503's connect limiter, so a burst of N opens ceil(N / streams)
    /// connections.
    fn should_grow(slots: &[Slot<C>], limits: RouteLimits) -> bool {
        slots.is_empty()
            || (slots.len() < limits.max_connections
                && slots
                    .iter()
                    .filter(|slot| !slot.retired)
                    .all(|slot| slot.in_flight() >= limits.streams_per_connection))
    }

    /// Records what a request learned, and releases its place.
    pub(crate) fn report(&self, mut lease: Lease<C>, outcome: Outcome) -> Option<RouteChange> {
        let was_probe = lease.probe.take().is_some();
        let mut state = self.state.lock().unwrap();
        // By reference: `Lease` implements `Drop`, so its fields cannot be
        // moved out.
        let change = match &lease.ticket {
            Ticket::Probe => Self::report_probe(&mut state, outcome),
            Ticket::Http1 => None,
            Ticket::Http2 { slot_id } => Self::report_http2(&mut state, *slot_id, outcome),
        };
        drop(state);
        if was_probe || change.is_some() {
            self.changed.notify_waiters();
        }
        change
    }

    fn report_probe(state: &mut State<C>, outcome: Outcome) -> Option<RouteChange> {
        match outcome {
            Outcome::Answered(Protocol::Http2) => {
                state.mode = Mode::Http2 {
                    slots: Vec::new(),
                    retirements_in_a_row: 0,
                };
                Some(RouteChange::Decided(Protocol::Http2))
            }
            Outcome::Answered(Protocol::Http1) => {
                state.mode = Mode::Http1 { conn: None };
                Some(RouteChange::Decided(Protocol::Http1))
            }
            Outcome::Failed => {
                state.mode = Mode::Probing { probing: false };
                None
            }
        }
    }

    fn report_http2(state: &mut State<C>, slot_id: u64, outcome: Outcome) -> Option<RouteChange> {
        let Mode::Http2 {
            slots,
            retirements_in_a_row,
        } = &mut state.mode
        else {
            return None;
        };
        let slot = slots
            .iter_mut()
            .find(|slot| slot.id == slot_id && !slot.retired)?;
        slot.connected = true;
        if let Outcome::Answered(_) = outcome {
            slot.failures_in_a_row = 0;
            *retirements_in_a_row = 0;
            return None;
        }
        slot.failures_in_a_row += 1;
        if slot.failures_in_a_row < FAILURES_TO_RETIRE {
            return None;
        }
        slot.retired = true;
        *retirements_in_a_row += 1;
        if *retirements_in_a_row < RETIREMENTS_TO_REPROBE {
            return Some(RouteChange::Retired);
        }
        state.fallbacks += 1;
        if state.fallbacks >= FALLBACKS_TO_PIN {
            // A broken HTTP/2 path (a middlebox, say) would otherwise bounce
            // between probing and failing for the whole flight.
            state.mode = Mode::Http1 { conn: None };
            Some(RouteChange::Pinned)
        } else {
            state.mode = Mode::Probing { probing: false };
            Some(RouteChange::Reprobing)
        }
    }

    /// A probe dropped unreported (its request cancelled): the next waiting
    /// request probes instead.
    fn abandon_probe(&self) {
        let mut state = self.state.lock().unwrap();
        if let Mode::Probing { probing } = &mut state.mode {
            *probing = false;
        }
        drop(state);
        self.changed.notify_waiters();
    }
}

/// Requests one HTTP/2 connection carries: the lowest stream limit any
/// provider advertised on 2026-12-13 (Bing and Google 100, Mapbox and USGS
/// 128). reqwest cannot read a server's own SETTINGS, so this is a planning
/// figure: a server allowing more leaves streams unused, one allowing fewer
/// makes requests wait inside their connection, never opens more sockets.
pub const STREAMS_PER_CONNECTION: usize = 100;

/// HTTP/2 connections per host for `requests_in_flight` (both lanes' HTTP
/// permits): low 512 -> 6, medium 1,024 -> 11, high 1,536 -> 16, max 2,048 -> 21.
pub fn http2_connections_per_host(requests_in_flight: usize) -> usize {
    requests_in_flight.div_ceil(STREAMS_PER_CONNECTION).max(1)
}

impl RouteLimits {
    /// The caps for a client carrying at most `requests_in_flight` at once.
    pub fn for_requests_in_flight(requests_in_flight: usize) -> Self {
        Self {
            streams_per_connection: STREAMS_PER_CONNECTION,
            max_connections: http2_connections_per_host(requests_in_flight),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_levels_requests_fit_its_connections_at_a_full_load() {
        use crate::config::NetworkLevel;
        for level in NetworkLevel::ALL {
            let requests = 2 * level.scale(1024);
            assert!(
                http2_connections_per_host(requests) * STREAMS_PER_CONNECTION >= requests,
                "{level:?}: {requests} requests fit at {STREAMS_PER_CONNECTION} per connection"
            );
        }
    }

    #[test]
    fn connections_per_host_follow_the_levels() {
        use crate::config::NetworkLevel;
        let at = |level: NetworkLevel| http2_connections_per_host(2 * level.scale(1024));
        assert_eq!(at(NetworkLevel::Low), 6);
        assert_eq!(at(NetworkLevel::Medium), 11);
        assert_eq!(at(NetworkLevel::High), 16);
        assert_eq!(at(NetworkLevel::Max), 21);
    }

    /// A connection that is only an identity.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct Fake(pub usize);

    /// Opens fakes and records every kind it was asked for.
    #[derive(Default)]
    pub(super) struct Opener {
        opened: Mutex<Vec<ConnectionKind>>,
    }

    impl Opener {
        pub(super) fn open(&self, kind: ConnectionKind) -> Result<Arc<Fake>, ProviderError> {
            let mut opened = self.opened.lock().unwrap();
            opened.push(kind);
            Ok(Arc::new(Fake(opened.len())))
        }

        pub(super) fn count(&self, kind: ConnectionKind) -> usize {
            self.opened
                .lock()
                .unwrap()
                .iter()
                .filter(|k| **k == kind)
                .count()
        }
    }

    pub(super) const LIMITS: RouteLimits = RouteLimits {
        streams_per_connection: 2,
        max_connections: 3,
    };

    /// Probes the route and reports `protocol`.
    pub(super) async fn decide(route: &Arc<HostRoute<Fake>>, opener: &Opener, protocol: Protocol) {
        let probe = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(probe.kind(), ConnectionKind::Probe);
        route.report(probe, Outcome::Answered(protocol));
    }

    /// The lease a request gets on its next poll: the report or drop before
    /// it must have woken it (or left a lease free), so a request that would
    /// wait fails the test rather than hang it.
    async fn woken<L>(waiting: &mut std::pin::Pin<Box<L>>) -> Lease<Fake>
    where
        L: std::future::Future<Output = Result<Lease<Fake>, ProviderError>>,
    {
        match futures::poll!(waiting.as_mut()) {
            std::task::Poll::Ready(lease) => lease.unwrap(),
            std::task::Poll::Pending => panic!("the waiting request was not woken"),
        }
    }

    #[tokio::test]
    async fn a_second_request_gets_no_lease_while_the_probe_is_out() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        let probe = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(probe.kind(), ConnectionKind::Probe);

        let mut waiting = Box::pin(route.lease(|k| opener.open(k)));
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "a second request waits while the probe is out"
        );
        assert_eq!(opener.count(ConnectionKind::Probe), 1);

        let change = route.report(probe, Outcome::Answered(Protocol::Http2));
        assert_eq!(change, Some(RouteChange::Decided(Protocol::Http2)));
        assert_eq!(woken(&mut waiting).await.kind(), ConnectionKind::Http2);
        assert_eq!(route.protocol(), Some(Protocol::Http2));
    }

    #[tokio::test]
    async fn a_failed_probe_lets_the_next_request_probe() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        let probe = route.lease(|k| opener.open(k)).await.unwrap();
        let mut waiting = Box::pin(route.lease(|k| opener.open(k)));
        assert!(futures::poll!(&mut waiting).is_pending());

        assert_eq!(route.report(probe, Outcome::Failed), None);
        let next = woken(&mut waiting).await;
        assert_eq!(next.kind(), ConnectionKind::Probe);
        assert_eq!(opener.count(ConnectionKind::Probe), 2);
        assert_eq!(route.protocol(), None);

        // With nobody waiting: the next request to come probes.
        assert_eq!(route.report(next, Outcome::Failed), None);
        let mut after = Box::pin(route.lease(|k| opener.open(k)));
        assert_eq!(woken(&mut after).await.kind(), ConnectionKind::Probe);
    }

    #[tokio::test]
    async fn a_probe_dropped_unanswered_lets_the_next_request_probe() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        let probe = route.lease(|k| opener.open(k)).await.unwrap();
        let mut waiting = Box::pin(route.lease(|k| opener.open(k)));
        assert!(futures::poll!(&mut waiting).is_pending());

        drop(probe); // a cancelled job (#300) drops its request mid-probe
        assert_eq!(woken(&mut waiting).await.kind(), ConnectionKind::Probe);
        assert_eq!(opener.count(ConnectionKind::Probe), 2);
    }

    #[tokio::test]
    async fn the_probe_connection_is_not_kept_once_the_host_is_decided() {
        for protocol in [Protocol::Http2, Protocol::Http1] {
            let route = HostRoute::<Fake>::new(LIMITS);
            let opener = Opener::default();
            let probe = route.lease(|k| opener.open(k)).await.unwrap();
            let weak = Arc::downgrade(&probe.conn);
            route.report(probe, Outcome::Answered(protocol));
            assert!(
                weak.upgrade().is_none(),
                "the probe's client (its socket) goes with the probe on {protocol}"
            );
        }
    }

    #[tokio::test]
    async fn dropped_leases_never_retire_a_connection() {
        // The executor drops an attempt at its own timeout: the request is
        // never reported, so it counts nothing against its connection.
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        for _ in 0..FAILURES_TO_RETIRE + 2 {
            drop(route.lease(|k| opener.open(k)).await.unwrap());
        }
        let _next = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(opener.count(ConnectionKind::Http2), 1);
        assert_eq!(route.protocol(), Some(Protocol::Http2));
    }

    #[tokio::test]
    async fn an_http1_host_shares_one_connection() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http1).await;
        let a = route.lease(|k| opener.open(k)).await.unwrap();
        let b = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(a.kind(), ConnectionKind::Http1);
        assert_eq!(a.connection(), b.connection());
        assert_eq!(opener.count(ConnectionKind::Http1), 1);
        assert_eq!(route.protocol(), Some(Protocol::Http1));
    }

    #[tokio::test]
    async fn an_http2_host_gets_an_http2_connection() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let lease = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(lease.kind(), ConnectionKind::Http2);
        assert_eq!(opener.count(ConnectionKind::Http2), 1);
    }

    /// Leases `n` places on an HTTP/2 route and keeps them.
    async fn hold(route: &Arc<HostRoute<Fake>>, opener: &Opener, n: usize) -> Vec<Lease<Fake>> {
        let mut leases = Vec::new();
        for _ in 0..n {
            leases.push(route.lease(|k| opener.open(k)).await.unwrap());
        }
        leases
    }

    #[tokio::test]
    async fn a_connection_fills_before_another_opens() {
        let route = HostRoute::<Fake>::new(LIMITS); // 2 streams, 3 connections
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let mut held = hold(&route, &opener, 2).await; // A: 2 in flight
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            1,
            "A takes a full load"
        );
        route.report(held.remove(0), Outcome::Answered(Protocol::Http2)); // A connected, 1 in flight
        held.extend(hold(&route, &opener, 1).await); // A: 2 again
        assert_eq!(opener.count(ConnectionKind::Http2), 1, "A had room: no B");
        let _more = hold(&route, &opener, 1).await;
        assert_eq!(opener.count(ConnectionKind::Http2), 2, "A full: B opens");
    }

    #[tokio::test]
    async fn a_connection_still_opening_takes_no_more_than_a_full_load() {
        let route = HostRoute::<Fake>::new(LIMITS); // 2 streams, 3 connections
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let held = hold(&route, &opener, 3).await; // no reports: A is still opening
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            2,
            "A opening and full: B opens"
        );
        assert_eq!(held[0].connection(), held[1].connection());
        assert_ne!(
            held[2].connection(),
            held[0].connection(),
            "the third request goes on B"
        );
    }

    #[tokio::test]
    async fn a_burst_opens_a_connection_per_full_load_up_to_the_cap() {
        let limits = RouteLimits {
            streams_per_connection: 100,
            max_connections: 16,
        };
        let route = HostRoute::<Fake>::new(limits);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let _burst = hold(&route, &opener, 1000).await; // no reports: all still opening
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            10,
            "one connection per 100 requests, never one per request"
        );
        let _more = hold(&route, &opener, 1000).await;
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            16,
            "the cap, and never more"
        );
    }

    #[tokio::test]
    async fn the_cap_is_never_exceeded() {
        let limits = RouteLimits {
            streams_per_connection: 1,
            max_connections: 3,
        };
        let route = HostRoute::<Fake>::new(limits);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let mut held = hold(&route, &opener, 50).await; // all still opening
        assert_eq!(opener.count(ConnectionKind::Http2), 3);
        for lease in held.drain(..3) {
            route.report(lease, Outcome::Answered(Protocol::Http2)); // all three connected
        }
        held.extend(hold(&route, &opener, 50).await);
        assert_eq!(opener.count(ConnectionKind::Http2), 3);
    }

    #[tokio::test]
    async fn requests_go_to_the_least_busy_connection() {
        let limits = RouteLimits {
            streams_per_connection: 2,
            max_connections: 2,
        };
        let route = HostRoute::<Fake>::new(limits);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let mut held = hold(&route, &opener, 3).await; // A: 2, B: 1
        let (a, b) = (Arc::clone(&held[0].conn), Arc::clone(&held[2].conn));
        assert_ne!(a, b);
        let next = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(*next.connection(), *b, "B has 1, A has 2");
        held.drain(..2); // A: 0, B: 2
        let after = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(*after.connection(), *a, "A has 0, B has 2");
        assert_eq!(opener.count(ConnectionKind::Http2), 2);
    }

    #[tokio::test]
    async fn a_dropped_lease_releases_its_place() {
        let limits = RouteLimits {
            streams_per_connection: 2,
            max_connections: 2,
        };
        let route = HostRoute::<Fake>::new(limits);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let held = hold(&route, &opener, 2).await; // A: 2, full
        drop(held); // both cancelled: A is empty again
        let _two = hold(&route, &opener, 2).await;
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            1,
            "A had room again; no B"
        );
    }

    /// Fails `n` requests in a row on the connection the next lease gets.
    async fn fail_on_next(
        route: &Arc<HostRoute<Fake>>,
        opener: &Opener,
        n: u32,
    ) -> Vec<Option<RouteChange>> {
        let mut changes = Vec::new();
        for _ in 0..n {
            let lease = route.lease(|k| opener.open(k)).await.unwrap();
            changes.push(route.report(lease, Outcome::Failed));
        }
        changes
    }

    #[tokio::test]
    async fn three_failures_in_a_row_retire_a_connection() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let changes = fail_on_next(&route, &opener, 3).await;
        assert_eq!(changes, vec![None, None, Some(RouteChange::Retired)]);
        let _fresh = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            2,
            "the slot got a fresh connection"
        );
    }

    #[tokio::test]
    async fn an_answer_between_failures_keeps_the_connection() {
        // A 404 is an answer: it says the connection works (spec section 4).
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        fail_on_next(&route, &opener, 2).await;
        let lease = route.lease(|k| opener.open(k)).await.unwrap();
        route.report(lease, Outcome::Answered(Protocol::Http2));
        assert_eq!(fail_on_next(&route, &opener, 2).await, vec![None, None]);
        assert_eq!(opener.count(ConnectionKind::Http2), 1);
    }

    #[tokio::test]
    async fn three_retirements_in_a_row_send_the_host_back_to_probing() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        fail_on_next(&route, &opener, 3).await;
        fail_on_next(&route, &opener, 3).await;
        let last = fail_on_next(&route, &opener, 3).await;
        assert_eq!(last[2], Some(RouteChange::Reprobing));
        assert_eq!(route.protocol(), None);
        let next = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(next.kind(), ConnectionKind::Probe);
    }

    #[tokio::test]
    async fn the_second_fallback_pins_the_host_to_http1() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        for round in 0..2 {
            decide(&route, &opener, Protocol::Http2).await;
            for _ in 0..2 {
                fail_on_next(&route, &opener, 3).await;
            }
            let last = fail_on_next(&route, &opener, 3).await;
            let expected = if round == 0 {
                RouteChange::Reprobing
            } else {
                RouteChange::Pinned
            };
            assert_eq!(last[2], Some(expected));
        }
        assert_eq!(route.protocol(), Some(Protocol::Http1));
        let lease = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(lease.kind(), ConnectionKind::Http1);
    }

    #[tokio::test]
    async fn reports_from_a_retired_connection_are_ignored() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let late = route.lease(|k| opener.open(k)).await.unwrap(); // on A
        fail_on_next(&route, &opener, 3).await; // A retired
        assert_eq!(route.report(late, Outcome::Failed), None);
    }

    #[tokio::test]
    async fn retired_connections_are_replaced_one_at_a_time() {
        let route = HostRoute::<Fake>::new(LIMITS); // 2 streams, 3 connections
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        // Slot A takes a full load, slot B the third request; both connected.
        let mut held = hold(&route, &opener, 3).await; // A: 2, B: 1
        assert_eq!(opener.count(ConnectionKind::Http2), 2);
        route.report(held.remove(2), Outcome::Answered(Protocol::Http2)); // B connected
        route.report(held.remove(0), Outcome::Answered(Protocol::Http2)); // A connected
        drop(held);
        // Retire both: four leases (two each) then two more (one each), all
        // reported failed, with no lease in between that could replace a slot.
        let mut retired = 0;
        for n in [4, 2] {
            for lease in hold(&route, &opener, n).await {
                if route.report(lease, Outcome::Failed) == Some(RouteChange::Retired) {
                    retired += 1;
                }
            }
        }
        assert_eq!(retired, 2, "both slots retired");
        let before = opener.count(ConnectionKind::Http2);
        let first = route.lease(|k| opener.open(k)).await.unwrap();
        let second = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            before + 1,
            "one replacement opens while it is still connecting"
        );
        drop(second);
        route.report(first, Outcome::Answered(Protocol::Http2)); // replacement connected
        let _third = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            before + 2,
            "the second replacement opens once the first has connected"
        );
    }

    #[tokio::test]
    async fn a_retired_connection_still_counts_toward_the_cap() {
        let limits = RouteLimits {
            streams_per_connection: 1,
            max_connections: 2,
        };
        let route = HostRoute::<Fake>::new(limits);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        let a = route.lease(|k| opener.open(k)).await.unwrap(); // A: 1, full, still opening
        let changes = fail_on_next(&route, &opener, 3).await; // B grown, then retired
        assert_eq!(changes, vec![None, None, Some(RouteChange::Retired)]);
        assert_eq!(opener.count(ConnectionKind::Http2), 2);
        let c = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            2,
            "A full, but A and retired B fill the cap, and B waits while A opens"
        );
        assert_eq!(c.connection(), a.connection());
        drop(c);
        route.report(a, Outcome::Answered(Protocol::Http2)); // A connected
        let _d = route.lease(|k| opener.open(k)).await.unwrap();
        assert_eq!(
            opener.count(ConnectionKind::Http2),
            3,
            "B is replaced in place once nothing is opening"
        );
    }

    #[tokio::test]
    async fn an_answer_between_retirements_keeps_the_host_on_http2() {
        let route = HostRoute::<Fake>::new(LIMITS);
        let opener = Opener::default();
        decide(&route, &opener, Protocol::Http2).await;
        fail_on_next(&route, &opener, 3).await;
        fail_on_next(&route, &opener, 3).await;
        let lease = route.lease(|k| opener.open(k)).await.unwrap();
        route.report(lease, Outcome::Answered(Protocol::Http2));
        let mut changes = fail_on_next(&route, &opener, 3).await;
        changes.extend(fail_on_next(&route, &opener, 3).await);
        assert!(!changes.contains(&Some(RouteChange::Reprobing)));
        assert_eq!(route.protocol(), Some(Protocol::Http2));
    }
}
