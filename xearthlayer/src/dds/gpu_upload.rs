//! Upload slots (#486): where a caller writes its tile's level 0 for the
//! GPU, on its own thread, under the CPU permit it holds, so the GPU worker
//! only records and submits.
//!
//! A slot is one of the worker's resource sets (#425): its persistently
//! mapped upload buffer, behind an [`UploadTarget`]. The worker publishes a
//! slot when the set is free and its buffer mapped; a caller claims it,
//! writes level 0 and sends its request with the claim; the worker takes the
//! slot over with the tile and publishes it again once the tile is finished
//! and the buffer mapped again. A claim dropped unused (the tile went to the
//! CPU, its job was cancelled, the worker handed it back) frees the slot at
//! once: the worker never unmapped it.
//!
//! # Demand first, and prefetch one tile ahead
//!
//! #421's ordering holds through the claims. A freed slot goes to a demand
//! caller first. Prefetch may hold every slot, but only one of them claimed
//! and not yet begun by the worker: the next prefetch tile is written while
//! the one before is on the GPU, so the worker begins it the moment that one
//! finishes, and no prefetch tile is written further ahead than that.
//!
//! With every slot held for prefetch, a demand caller waits for the slot of
//! the prefetch tile in flight, and the written prefetch tile must not be
//! begun ahead of it. So the slots publish whether a demand tile is coming
//! ([`UploadSlots::demand_coming`]): a demand caller waits for a slot, or
//! holds one the worker has not begun. While one is coming the worker takes
//! no prefetch request, and it is woken when that changes, also when the
//! demand tile never comes (its claim dropped, its caller gone, the slots
//! closed). A demand tile still waits behind one prefetch tile at most: the
//! one in flight when its caller asked. The written prefetch tile keeps its
//! slot while it is held, so until the demand tiles pause, demand has the
//! other slots only.
//!
//! # The queue-age valve at the grant
//!
//! A demand caller that waited for a slot past the worker's deadline
//! ([`HangRule::waited_out`]) is answered [`ClaimRefused::WaitedOut`] when
//! its turn for a slot comes, and the slot goes to the next waiter: its
//! tile is the CPU's before it writes 64 MiB into a slot the worker would
//! hand back. The worker gives its rule and clock with
//! [`UploadSlots::judge_waits`].

use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use image::RgbaImage;
use tokio::sync::{oneshot, watch};

use super::gpu_channel::{GpuLane, HangRule, SharedClock};
use super::DdsError;

/// The memory a slot's level 0 is written into: the mapped upload buffer in
/// production, a `Vec` in tests.
pub trait UploadTarget: Send + Sync {
    /// Writes `image` as level 0, every byte the GPU reads.
    fn write(&self, image: &RgbaImage) -> Result<(), DdsError>;
}

/// One slot's state.
enum Slot {
    /// Not published: being made, or after [`UploadSlots::close`].
    Gone,
    /// Free, its memory ready to write.
    Free(Arc<dyn UploadTarget>),
    /// Claimed by a caller of this lane, who holds a [`SlotClaim`]: being
    /// written, or written and sent, and not begun by the worker.
    Claimed(GpuLane),
    /// Taken over by the worker with the tile of a caller of this lane, until
    /// the worker publishes it again: the tile is begun.
    TakenOver(GpuLane),
}

impl Slot {
    /// The state's name: `gone`, `free`, `demand` or `prefetch` (the lane
    /// that claimed it), `demand begun` or `prefetch begun` (taken over).
    fn name(&self) -> &'static str {
        match self {
            Slot::Gone => "gone",
            Slot::Free(_) => "free",
            Slot::Claimed(GpuLane::Demand) => "demand",
            Slot::Claimed(GpuLane::Prefetch) => "prefetch",
            Slot::TakenOver(GpuLane::Demand) => "demand begun",
            Slot::TakenOver(GpuLane::Prefetch) => "prefetch begun",
        }
    }

    /// Whether a caller of `lane` holds it and the worker has not begun
    /// its tile.
    fn claimed_for(&self, lane: GpuLane) -> bool {
        matches!(self, Slot::Claimed(by) if *by == lane)
    }
}

/// Why a caller got no slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimRefused {
    /// The slots are closed, for this reason: the GPU failed or its worker
    /// stopped.
    Closed(String),
    /// The caller waited `waited` for a slot, past the worker's `deadline`
    /// ([`HangRule::waited_out`]): its tile is the CPU's. Demand callers
    /// only; the GPU is not at fault.
    WaitedOut {
        /// From the caller's asking to its turn for a slot.
        waited: Duration,
        /// The worker's deadline.
        deadline: Duration,
    },
}

/// A caller waiting for a slot.
struct Waiter {
    /// Its name in the queue, for the caller to leave by.
    id: u64,
    /// When it asked: what the valve judges, and what its claim carries.
    asked_at: Instant,
    answer: oneshot::Sender<Result<SlotClaim, ClaimRefused>>,
}

/// The worker's queue-age valve (#420), applied at the grant.
struct Valve {
    rule: HangRule,
    /// The worker's clock, which the callers' `asked_at` is read on.
    clock: SharedClock,
}

struct Table {
    slots: Vec<Slot>,
    /// By lane (`GpuLane::index`), oldest first.
    waiting: [VecDeque<Waiter>; 2],
    /// The next waiter's id.
    next_waiter: u64,
    closed: Option<String>,
    /// `None` until the worker gives it: no wait is judged.
    valve: Option<Valve>,
}

impl Table {
    /// Whether a caller of `lane` may claim a slot now: demand always,
    /// prefetch only while no slot is claimed for prefetch and not begun.
    /// A prefetch slot the worker took over does not count: its tile is in
    /// flight, and the next one is written meanwhile.
    fn allows(&self, lane: GpuLane) -> bool {
        lane == GpuLane::Demand || !self.slots.iter().any(|s| s.claimed_for(GpuLane::Prefetch))
    }

    /// The first free slot, taken for `lane`, and its memory.
    fn take_free(&mut self, lane: GpuLane) -> Option<(usize, Arc<dyn UploadTarget>)> {
        let index = self.slots.iter().position(|s| matches!(s, Slot::Free(_)))?;
        match std::mem::replace(&mut self.slots[index], Slot::Claimed(lane)) {
            Slot::Free(target) => Some((index, target)),
            other => {
                self.slots[index] = other;
                None
            }
        }
    }

    /// Whether a demand tile is coming to the worker: a demand caller
    /// holds a slot the worker has not begun (being written, or sent and
    /// queued), or waits for one. Never once the slots are closed: no
    /// tile comes through them any more. The one place this is decided.
    ///
    /// A waiting caller counts only while some slot is not a written
    /// prefetch tile's: that slot comes to it without the worker's help
    /// (its tile finishes, or its claim is sent or dropped). When every
    /// slot is claimed for prefetch and not begun, which takes a unit of
    /// one slot, the caller's slot is freed only by the worker beginning
    /// that prefetch tile, so holding it for the caller would hold both
    /// for good.
    fn demand_coming(&self) -> bool {
        if self.closed.is_some() {
            return false;
        }
        let waits = !self.waiting[GpuLane::Demand.index()].is_empty();
        let all_written_prefetch = self.slots.iter().all(|s| s.claimed_for(GpuLane::Prefetch));
        self.slots.iter().any(|s| s.claimed_for(GpuLane::Demand))
            || (waits && !all_written_prefetch)
    }

    /// The valve's answer for a waiter of `lane` whose turn for a slot has
    /// come: refused when the lane has a deadline and its wait is past it.
    fn waited_out(&self, lane: GpuLane, asked_at: Instant) -> Option<ClaimRefused> {
        if !lane.has_deadline() {
            return None;
        }
        let valve = self.valve.as_ref()?;
        let waited = valve.clock.now().saturating_duration_since(asked_at);
        valve
            .rule
            .waited_out(waited)
            .then_some(ClaimRefused::WaitedOut {
                waited,
                deadline: valve.rule.deadline,
            })
    }
}

/// The table, locked. When the lock is given up, whether a demand tile is
/// coming is published if it changed: every change to the table is made
/// through this guard, so no path can leave the worker holding a prefetch
/// tile for a demand tile that is no longer coming.
struct Locked<'a> {
    table: MutexGuard<'a, Table>,
    coming: &'a watch::Sender<bool>,
}

impl Deref for Locked<'_> {
    type Target = Table;

    fn deref(&self) -> &Table {
        &self.table
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut Table {
        &mut self.table
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // Published under the table's lock, so the values are published in
        // the order the table took them.
        let now = self.table.demand_coming();
        self.coming
            .send_if_modified(|was| std::mem::replace(was, now) != now);
    }
}

/// A GPU unit's upload slots, shared by its worker and its callers.
pub struct UploadSlots {
    table: Mutex<Table>,
    /// Whether a demand tile is coming ([`Table::demand_coming`]), for the
    /// worker to read and to wait on.
    coming: watch::Sender<bool>,
}

impl UploadSlots {
    /// `count` slots, none published yet: claims wait for the worker.
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            table: Mutex::new(Table {
                slots: (0..count).map(|_| Slot::Gone).collect(),
                waiting: Default::default(),
                next_waiter: 0,
                closed: None,
                valve: None,
            }),
            coming: watch::Sender::new(false),
        })
    }

    fn lock(&self) -> Locked<'_> {
        Locked {
            table: self.table.lock().unwrap_or_else(PoisonError::into_inner),
            coming: &self.coming,
        }
    }

    /// How many slots there are: the most requests that can hold one, so
    /// what each of the worker's channels must hold.
    pub fn count(&self) -> usize {
        self.lock().slots.len()
    }

    /// Whether a demand tile is coming to the worker: a demand caller
    /// holds a slot the worker has not begun, or waits for one that will
    /// come to it without the worker beginning a prefetch tile. The worker
    /// takes no prefetch request while it reads `true`, and waits on the
    /// receiver's change, which every way the answer can change reaches: a
    /// claim, a claim dropped unused, a tile begun, a waiter gone, the
    /// close.
    pub fn demand_coming(&self) -> watch::Receiver<bool> {
        self.coming.subscribe()
    }

    /// The worker's queue-age valve (#420): from now on a waiter of a lane
    /// with a deadline whose turn for a slot comes after it waited past
    /// `rule`'s deadline on `clock` is refused
    /// ([`ClaimRefused::WaitedOut`]) and the slot goes to the next waiter.
    /// `clock` must be the clock the callers' `asked_at` is read on. The
    /// worker gives it before it publishes its first slot.
    pub fn judge_waits(&self, rule: HangRule, clock: SharedClock) {
        self.lock().valve = Some(Valve { rule, clock });
    }

    /// A slot for a tile of `lane`, whose caller asked at `asked_at` (the
    /// start of its wait for the GPU): at once when one is free and the lane
    /// allows it, else after the callers before it.
    ///
    /// Callers are queued at the future's first poll, so "before it" is by
    /// arrival, not by `asked_at`: pass the current instant as `asked_at`.
    /// A caller that drops the future leaves the queue at once.
    ///
    /// # Errors
    ///
    /// The slots are closed (the GPU failed or its worker stopped), or the
    /// caller waited past the worker's deadline ([`judge_waits`]).
    ///
    /// [`judge_waits`]: Self::judge_waits
    pub async fn claim(
        self: &Arc<Self>,
        lane: GpuLane,
        asked_at: Instant,
    ) -> Result<SlotClaim, ClaimRefused> {
        let (answer, mut waiting) = {
            let mut table = self.lock();
            if let Some(reason) = &table.closed {
                return Err(ClaimRefused::Closed(reason.clone()));
            }
            if table.waiting[lane.index()].is_empty() && table.allows(lane) {
                if let Some((index, target)) = table.take_free(lane) {
                    return Ok(SlotClaim {
                        slots: Arc::clone(self),
                        index,
                        lane,
                        target: Some(target),
                        asked_at,
                    });
                }
            }
            let id = table.next_waiter;
            table.next_waiter += 1;
            let (answer, rx) = oneshot::channel();
            table.waiting[lane.index()].push_back(Waiter {
                id,
                asked_at,
                answer,
            });
            let waiting = Waiting {
                slots: self,
                lane,
                id: Some(id),
            };
            (rx, waiting)
        };
        let answered = answer.await;
        // Answered: the table took the waiter out before it answered.
        waiting.id = None;
        answered.unwrap_or_else(|_| {
            Err(ClaimRefused::Closed(
                "the GPU's upload slots are gone".to_string(),
            ))
        })
    }

    /// The caller named `id` stopped waiting for a slot of `lane` before it
    /// was answered: it is out of the queue, so it no longer counts as a
    /// demand tile coming.
    fn leave(&self, lane: GpuLane, id: u64) {
        self.lock().waiting[lane.index()].retain(|waiter| waiter.id != id);
    }

    /// The worker: slot `index` is free, `target` its memory, ready to
    /// write. Valid for a slot never published or one the worker took over;
    /// anything else is a protocol violation (a debug assertion). After
    /// [`close`](Self::close) it stays gone.
    ///
    /// # Panics
    ///
    /// When `index` is `count` or more.
    pub fn publish(self: &Arc<Self>, index: usize, target: Arc<dyn UploadTarget>) {
        let mut table = self.lock();
        debug_assert!(
            matches!(table.slots[index], Slot::Gone | Slot::TakenOver(_)),
            "upload slot {index} published while {}",
            table.slots[index].name()
        );
        self.make_free(&mut table, index, target);
    }

    /// A claim dropped unused: its slot is free again.
    fn release(self: &Arc<Self>, index: usize, target: Arc<dyn UploadTarget>) {
        let mut table = self.lock();
        debug_assert!(
            matches!(table.slots[index], Slot::Claimed(_)),
            "upload slot {index} released while {}",
            table.slots[index].name()
        );
        self.make_free(&mut table, index, target);
    }

    /// Slot `index` is free with `target`, or gone after the close.
    fn make_free(self: &Arc<Self>, table: &mut Table, index: usize, target: Arc<dyn UploadTarget>) {
        if table.closed.is_some() {
            table.slots[index] = Slot::Gone;
            return;
        }
        table.slots[index] = Slot::Free(target);
        self.serve(table);
    }

    /// Hands free slots to the waiters: the oldest demand caller first, then
    /// the oldest prefetch caller the lane rule allows. A waiter the valve
    /// refuses is answered without a slot, and a waiter that left gives the
    /// slot to the next.
    fn serve(self: &Arc<Self>, table: &mut Table) {
        loop {
            let lane = if !table.waiting[GpuLane::Demand.index()].is_empty() {
                GpuLane::Demand
            } else if !table.waiting[GpuLane::Prefetch.index()].is_empty()
                && table.allows(GpuLane::Prefetch)
            {
                GpuLane::Prefetch
            } else {
                return;
            };
            let Some((index, target)) = table.take_free(lane) else {
                return;
            };
            let Some(waiter) = table.waiting[lane.index()].pop_front() else {
                table.slots[index] = Slot::Free(target);
                return;
            };
            if let Some(refused) = table.waited_out(lane, waiter.asked_at) {
                // Its tile is the CPU's, before it writes the slot the
                // worker would hand back: the slot goes to the next waiter.
                table.slots[index] = Slot::Free(target);
                let _ = waiter.answer.send(Err(refused));
                continue;
            }
            let claim = SlotClaim {
                slots: Arc::clone(self),
                index,
                lane,
                target: Some(target),
                asked_at: waiter.asked_at,
            };
            if let Err(Ok(mut unsent)) = waiter.answer.send(Ok(claim)) {
                // The caller left: its slot goes to the next waiter. Taken
                // out of the claim first, so its drop does not lock the table.
                if let Some(target) = unsent.target.take() {
                    table.slots[index] = Slot::Free(target);
                }
            }
        }
    }

    /// The worker's end (#420, #464): every waiter and every later claim is
    /// answered with `reason`, the free slots are dropped, and no demand
    /// tile is coming any more.
    pub fn close(&self, reason: &str) {
        let mut table = self.lock();
        if table.closed.is_some() {
            return;
        }
        table.closed = Some(reason.to_string());
        for slot in &mut table.slots {
            if matches!(slot, Slot::Free(_)) {
                *slot = Slot::Gone;
            }
        }
        for queue in &mut table.waiting {
            for waiter in queue.drain(..) {
                let _ = waiter
                    .answer
                    .send(Err(ClaimRefused::Closed(reason.to_string())));
            }
        }
    }

    /// Each slot by [`Slot::name`], for tests.
    #[cfg(test)]
    pub(crate) fn states(&self) -> Vec<&'static str> {
        self.lock().slots.iter().map(Slot::name).collect()
    }
}

/// A caller in the queue for a slot: dropped before its answer came (its
/// job was cancelled), it leaves the queue.
struct Waiting<'a> {
    slots: &'a UploadSlots,
    lane: GpuLane,
    /// `None` once answered.
    id: Option<u64>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.slots.leave(self.lane, id);
        }
    }
}

/// A caller's slot: write level 0 into it, then send it with the request.
/// Dropped before the worker takes it over, it is free again.
pub struct SlotClaim {
    slots: Arc<UploadSlots>,
    index: usize,
    lane: GpuLane,
    /// `None` once taken over (or handed on): the drop then frees nothing.
    target: Option<Arc<dyn UploadTarget>>,
    asked_at: Instant,
}

impl SlotClaim {
    /// The slot: the worker's resource set.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The lane it was claimed for.
    pub fn lane(&self) -> GpuLane {
        self.lane
    }

    /// When its caller asked: the start of the tile's wait for the GPU,
    /// which the queue-age valve judges (#420).
    pub fn asked_at(&self) -> Instant {
        self.asked_at
    }

    /// Writes `image` as level 0. CPU work: run it on a blocking thread.
    pub fn write(&self, image: &RgbaImage) -> Result<(), DdsError> {
        match &self.target {
            Some(target) => target.write(image),
            None => Err(DdsError::CompressionFailed(
                "the upload slot was already taken over".to_string(),
            )),
        }
    }

    /// The worker takes the slot with its tile, which is begun: it stays
    /// held until the worker publishes it again, not freed by this claim. A
    /// prefetch tile begun makes room for the next prefetch claim.
    pub fn take_over(mut self) -> usize {
        self.target = None;
        let slots = Arc::clone(&self.slots);
        let mut table = slots.lock();
        debug_assert!(
            matches!(table.slots[self.index], Slot::Claimed(_)),
            "upload slot {} taken over while {}",
            self.index,
            table.slots[self.index].name()
        );
        table.slots[self.index] = Slot::TakenOver(self.lane);
        slots.serve(&mut table);
        self.index
    }
}

impl Drop for SlotClaim {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            self.slots.release(self.index, target);
        }
    }
}

impl std::fmt::Debug for SlotClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotClaim")
            .field("index", &self.index)
            .field("lane", &self.lane)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    use super::test_slots::VecTarget;
    use crate::dds::gpu_channel::Clock;

    /// A clock the test moves.
    struct TestClock(Mutex<Instant>);

    impl TestClock {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(Instant::now())))
        }

        fn advance(&self, by: Duration) {
            *self.0.lock().unwrap() += by;
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    /// A one second deadline for a slot's wait.
    const RULE: HangRule = HangRule {
        deadline: Duration::from_secs(1),
        misses: 3,
    };

    fn closed(reason: &str) -> ClaimRefused {
        ClaimRefused::Closed(reason.to_string())
    }

    /// Two slots, both published.
    fn two_free() -> (Arc<UploadSlots>, [Arc<VecTarget>; 2]) {
        let slots = UploadSlots::new(2);
        let targets = [
            Arc::new(VecTarget::default()),
            Arc::new(VecTarget::default()),
        ];
        for (i, t) in targets.iter().enumerate() {
            slots.publish(i, t.clone());
        }
        (slots, targets)
    }

    fn now_claim(slots: &Arc<UploadSlots>, lane: GpuLane) -> Option<SlotClaim> {
        slots
            .claim(lane, Instant::now())
            .now_or_never()
            .map(|r| r.expect("not closed"))
    }

    #[test]
    fn a_free_slot_is_claimed_at_once_and_written() {
        let (slots, targets) = two_free();
        let claim = now_claim(&slots, GpuLane::Demand).expect("free");
        assert_eq!((claim.index(), claim.lane()), (0, GpuLane::Demand));
        claim.write(&RgbaImage::new(2, 1)).unwrap();
        assert_eq!(targets[0].0.lock().unwrap().len(), 8);
        assert_eq!(slots.states(), vec!["demand", "free"]);
        drop(claim);
        assert_eq!(
            slots.states(),
            vec!["free", "free"],
            "an unused claim frees its slot"
        );
    }

    #[test]
    fn a_slot_taken_over_stays_held_until_published() {
        let (slots, targets) = two_free();
        let index = now_claim(&slots, GpuLane::Demand).unwrap().take_over();
        assert_eq!(slots.states(), vec!["demand begun", "free"]);
        slots.publish(index, targets[index].clone());
        assert_eq!(slots.states(), vec!["free", "free"]);
    }

    #[test]
    fn a_claim_waits_for_the_first_publish() {
        let slots = UploadSlots::new(1);
        let mut waiting = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiting).now_or_never().is_none());
        slots.publish(0, Arc::new(VecTarget::default()));
        let claim = waiting.now_or_never().expect("served").unwrap();
        assert_eq!(claim.index(), 0);
    }

    /// Catches: a freed slot given in arrival order instead of demand first.
    #[test]
    fn a_freed_slot_goes_to_demand_first() {
        let (slots, _) = two_free();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut prefetch = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        let mut demand = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut prefetch).now_or_never().is_none());
        assert!((&mut demand).now_or_never().is_none());
        drop(a);
        assert!(
            prefetch.now_or_never().is_none(),
            "the prefetch caller came first, demand goes first"
        );
        assert_eq!(demand.now_or_never().unwrap().unwrap().index(), 0);
    }

    /// Catches: two prefetch tiles written ahead of the worker, which would
    /// make a demand tile wait behind two prefetch tiles (#421).
    #[test]
    fn at_most_one_slot_is_claimed_for_prefetch_and_not_begun() {
        let (slots, _) = two_free();
        let first = now_claim(&slots, GpuLane::Prefetch).expect("free");
        let mut second = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!(
            (&mut second).now_or_never().is_none(),
            "a slot is free, but not for prefetch"
        );
        let demand = now_claim(&slots, GpuLane::Demand).expect("demand takes it");
        assert_eq!(demand.index(), 1);
        drop(demand);
        assert!(
            (&mut second).now_or_never().is_none(),
            "still one claimed for prefetch"
        );
        drop(first);
        assert_eq!(
            second.now_or_never().unwrap().unwrap().lane(),
            GpuLane::Prefetch
        );
    }

    /// The A1 rule: the next prefetch tile is written while the one before
    /// is in flight, and no more than one is written ahead. Catches:
    /// prefetch held to one slot (the GPU idles while the next tile is
    /// written), and two prefetch slots claimed and not begun.
    #[test]
    fn prefetch_claims_a_second_slot_only_while_its_first_is_in_flight() {
        let (slots, targets) = two_free();
        let first = now_claim(&slots, GpuLane::Prefetch).expect("free");
        let mut second = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!(
            (&mut second).now_or_never().is_none(),
            "one prefetch slot is claimed and not begun"
        );
        let index = first.take_over();
        let second = second
            .now_or_never()
            .expect("served when the first is begun")
            .unwrap();
        assert_eq!((second.index(), second.lane()), (1, GpuLane::Prefetch));
        let mut third = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut third).now_or_never().is_none(), "both slots are held");
        slots.publish(index, targets[index].clone());
        assert!(
            (&mut third).now_or_never().is_none(),
            "a slot is free, but the second is still claimed and not begun"
        );
        second.take_over();
        assert_eq!(third.now_or_never().unwrap().unwrap().index(), 0);
    }

    #[test]
    fn a_waiter_that_left_does_not_lose_the_slot() {
        let (slots, _) = two_free();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut gone = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut gone).now_or_never().is_none());
        let mut next = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut next).now_or_never().is_none());
        drop(gone);
        drop(a);
        assert_eq!(next.now_or_never().unwrap().unwrap().index(), 0);
    }

    #[test]
    fn closing_answers_every_waiter_and_every_later_claim() {
        let (slots, _) = two_free();
        let _a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let waiting = slots.claim(GpuLane::Demand, Instant::now());
        let mut waiting = Box::pin(waiting);
        assert!((&mut waiting).now_or_never().is_none());
        let mut prefetch_waiting = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut prefetch_waiting).now_or_never().is_none());
        slots.close("GPU device lost: test");
        assert_eq!(
            prefetch_waiting.now_or_never().unwrap().unwrap_err(),
            closed("GPU device lost: test")
        );
        assert_eq!(
            waiting.now_or_never().unwrap().unwrap_err(),
            closed("GPU device lost: test")
        );
        let later = slots
            .claim(GpuLane::Prefetch, Instant::now())
            .now_or_never()
            .unwrap();
        assert_eq!(later.unwrap_err(), closed("GPU device lost: test"));
        drop(_a);
        assert_eq!(
            slots.states(),
            vec!["gone", "demand"],
            "a slot freed after the close is gone"
        );
    }

    /// Catches: a waiter served and then dropped (a cancelled caller) losing
    /// the slot it was sent.
    #[test]
    fn a_waiter_served_and_then_dropped_passes_its_slot_on() {
        let (slots, _) = two_free();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut first = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut first).now_or_never().is_none());
        let mut second = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut second).now_or_never().is_none());
        drop(a); // serves `first`, which never polls again
        drop(first);
        assert_eq!(second.now_or_never().unwrap().unwrap().index(), 0);
    }

    /// Catches: a served claim carrying the time it was served, not the time
    /// its caller asked, and a served claim that cannot write.
    #[test]
    fn a_served_claim_keeps_its_callers_asked_at_and_writes() {
        let (slots, targets) = two_free();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let asked_at = Instant::now();
        let mut waiting = Box::pin(slots.claim(GpuLane::Demand, asked_at));
        assert!((&mut waiting).now_or_never().is_none());
        drop(a);
        let served = waiting.now_or_never().unwrap().unwrap();
        assert_eq!(served.asked_at(), asked_at);
        served.write(&RgbaImage::new(3, 1)).unwrap();
        assert_eq!(targets[0].0.lock().unwrap().len(), 12);
    }

    /// Catches: the youngest waiter served first (`pop_back`).
    #[test]
    fn the_oldest_waiter_of_a_lane_is_served_first() {
        for lane in GpuLane::ALL {
            let (slots, _) = two_free();
            let a = now_claim(&slots, GpuLane::Demand).unwrap();
            let _b = now_claim(&slots, GpuLane::Demand).unwrap();
            let mut older = Box::pin(slots.claim(lane, Instant::now()));
            assert!((&mut older).now_or_never().is_none());
            let mut younger = Box::pin(slots.claim(lane, Instant::now()));
            assert!((&mut younger).now_or_never().is_none());
            drop(a);
            assert!(
                (&mut younger).now_or_never().is_none(),
                "{lane:?}: the younger waits"
            );
            assert_eq!(older.now_or_never().unwrap().unwrap().index(), 0);
        }
    }

    #[test]
    fn closing_drops_a_free_slot_and_answers_a_later_claim() {
        let slots = UploadSlots::new(2);
        let target = Arc::new(VecTarget::default());
        slots.publish(0, target.clone());
        slots.close("stopped");
        assert_eq!(slots.states(), vec!["gone", "gone"]);
        assert_eq!(Arc::strong_count(&target), 1, "the free target is released");
        let later = slots
            .claim(GpuLane::Demand, Instant::now())
            .now_or_never()
            .unwrap();
        assert_eq!(later.unwrap_err(), closed("stopped"));
    }

    #[test]
    fn a_slot_published_after_the_close_stays_gone() {
        let slots = UploadSlots::new(1);
        slots.close("stopped");
        slots.publish(0, Arc::new(VecTarget::default()));
        assert_eq!(slots.states(), vec!["gone"]);
    }

    // ---------------------------------------------------------------------
    // Whether a demand tile is coming
    // ---------------------------------------------------------------------

    /// Whether a demand tile is coming now, and whether that changed since
    /// the receiver was last read.
    fn coming(rx: &mut watch::Receiver<bool>) -> (bool, bool) {
        let changed = rx.has_changed().expect("the slots are alive");
        (*rx.borrow_and_update(), changed)
    }

    /// Catches: a demand claim that is being written, or was sent and is
    /// not begun, not counted (the worker would begin a prefetch tile ahead
    /// of it), and a begun demand tile still counted (the worker would hold
    /// the prefetch tile behind it for good).
    #[test]
    fn a_demand_tile_is_coming_from_its_claim_until_the_worker_begins_it() {
        let (slots, _) = two_free();
        let mut rx = slots.demand_coming();
        assert_eq!(coming(&mut rx), (false, false));
        let prefetch = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert_eq!(coming(&mut rx), (false, false), "prefetch is not demand");
        let demand = now_claim(&slots, GpuLane::Demand).unwrap();
        assert_eq!(coming(&mut rx), (true, true));
        prefetch.take_over();
        assert_eq!(coming(&mut rx), (true, false));
        demand.take_over();
        assert_eq!(coming(&mut rx), (false, true), "begun: no longer coming");
    }

    /// Catches: the worker not told when a claimed demand tile never comes.
    #[test]
    fn a_demand_claim_dropped_unsent_is_no_longer_coming() {
        let (slots, _) = two_free();
        let mut rx = slots.demand_coming();
        let demand = now_claim(&slots, GpuLane::Demand).unwrap();
        assert_eq!(coming(&mut rx), (true, true));
        drop(demand);
        assert_eq!(coming(&mut rx), (false, true));
    }

    /// Both slots held by prefetch, one tile in flight and one written:
    /// a demand caller waiting for a slot is coming, until it leaves.
    /// Catches: a waiting caller not counted (the written prefetch tile
    /// would be begun ahead of it), and one that left still counted until a
    /// slot is next freed (the worker would hold the prefetch tile for a
    /// caller that is gone).
    #[test]
    fn a_demand_caller_waiting_is_coming_until_it_leaves() {
        let (slots, _) = two_free();
        let mut rx = slots.demand_coming();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let _written = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert_eq!(slots.states(), vec!["prefetch begun", "prefetch"]);
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiter).now_or_never().is_none());
        assert_eq!(coming(&mut rx), (true, true));
        let mut second = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut second).now_or_never().is_none());
        drop(waiter);
        assert_eq!(coming(&mut rx), (true, false), "another still waits");
        drop(second);
        assert_eq!(coming(&mut rx), (false, true));
    }

    /// With every slot a written prefetch tile's (one slot), only the
    /// worker beginning that tile frees a slot for the waiting demand
    /// caller, so the tile is not held for it. Catches: the worker and the
    /// caller waiting for each other.
    #[test]
    fn a_demand_caller_waiting_on_written_prefetch_tiles_alone_holds_nothing() {
        let slots = UploadSlots::new(1);
        let target = Arc::new(VecTarget::default());
        slots.publish(0, target.clone());
        let mut rx = slots.demand_coming();
        let written = now_claim(&slots, GpuLane::Prefetch).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiter).now_or_never().is_none());
        assert_eq!(
            coming(&mut rx),
            (false, false),
            "the worker begins the tile"
        );
        let index = written.take_over();
        assert_eq!(
            coming(&mut rx),
            (true, true),
            "its slot comes to the caller"
        );
        slots.publish(index, target);
        let claim = waiter.now_or_never().expect("served").unwrap();
        assert_eq!(coming(&mut rx), (true, false));
        drop(claim);
        assert_eq!(coming(&mut rx), (false, true));
    }

    /// Catches: a waiter served and then dropped, whose claim is freed by
    /// its drop, leaving a demand tile coming.
    #[test]
    fn a_demand_waiter_served_and_then_dropped_is_no_longer_coming() {
        let (slots, _) = two_free();
        let mut rx = slots.demand_coming();
        let a = now_claim(&slots, GpuLane::Prefetch).unwrap();
        let b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiter).now_or_never().is_none());
        drop(a); // serves `waiter`, which never polls again
        b.take_over();
        assert_eq!(coming(&mut rx), (true, true), "the served claim");
        drop(waiter);
        assert_eq!(coming(&mut rx), (false, true));
        assert_eq!(slots.states(), vec!["free", "demand begun"]);
    }

    /// Catches: closed slots still saying a demand tile is coming, for a
    /// claim that can no longer be sent.
    #[test]
    fn closing_ends_the_demand_tile_coming() {
        let (slots, _) = two_free();
        let mut rx = slots.demand_coming();
        let _held = now_claim(&slots, GpuLane::Demand).unwrap();
        let _other = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiter).now_or_never().is_none());
        assert_eq!(coming(&mut rx), (true, true));
        slots.close("stopped");
        assert_eq!(coming(&mut rx), (false, true));
    }

    // ---------------------------------------------------------------------
    // The queue-age valve at the grant
    // ---------------------------------------------------------------------

    /// Catches: a demand caller past the deadline given the slot (it writes
    /// 64 MiB for a tile the worker hands back), and its slot lost instead
    /// of going to the next waiter.
    #[test]
    fn a_demand_waiter_past_the_deadline_is_refused_and_the_next_gets_the_slot() {
        let (slots, targets) = two_free();
        let clock = TestClock::new();
        slots.judge_waits(RULE, clock.clone());
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut late = Box::pin(slots.claim(GpuLane::Demand, clock.now()));
        assert!((&mut late).now_or_never().is_none());
        clock.advance(RULE.deadline + Duration::from_millis(1));
        let mut fresh = Box::pin(slots.claim(GpuLane::Demand, clock.now()));
        assert!((&mut fresh).now_or_never().is_none());
        drop(a);
        assert_eq!(
            late.now_or_never().unwrap().unwrap_err(),
            ClaimRefused::WaitedOut {
                waited: RULE.deadline + Duration::from_millis(1),
                deadline: RULE.deadline,
            }
        );
        let served = fresh.now_or_never().expect("the next waiter").unwrap();
        assert_eq!(served.index(), 0);
        assert!(
            targets[0].0.lock().unwrap().is_empty(),
            "nothing was written for the refused caller"
        );
    }

    /// Catches: `>=` for `>` (the worker's valve hands back past the
    /// deadline, not at it).
    #[test]
    fn a_demand_waiter_at_the_deadline_gets_its_slot() {
        let (slots, _) = two_free();
        let clock = TestClock::new();
        slots.judge_waits(RULE, clock.clone());
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, clock.now()));
        assert!((&mut waiter).now_or_never().is_none());
        clock.advance(RULE.deadline);
        drop(a);
        assert_eq!(waiter.now_or_never().unwrap().unwrap().index(), 0);
    }

    /// Prefetch has no deadline (#421): it waits for the GPU however long.
    #[test]
    fn a_prefetch_waiter_past_the_deadline_gets_its_slot() {
        let (slots, _) = two_free();
        let clock = TestClock::new();
        slots.judge_waits(RULE, clock.clone());
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Prefetch, clock.now()));
        assert!((&mut waiter).now_or_never().is_none());
        clock.advance(RULE.deadline * 10);
        drop(a);
        assert_eq!(waiter.now_or_never().unwrap().unwrap().index(), 0);
    }

    /// Without the worker's rule no wait is judged.
    #[test]
    fn no_wait_is_judged_before_the_worker_gives_its_rule() {
        let (slots, _) = two_free();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let _b = now_claim(&slots, GpuLane::Demand).unwrap();
        let now = Instant::now();
        let long_ago = now.checked_sub(Duration::from_secs(60)).unwrap_or(now);
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, long_ago));
        assert!((&mut waiter).now_or_never().is_none());
        drop(a);
        assert_eq!(waiter.now_or_never().unwrap().unwrap().index(), 0);
    }

    #[test]
    fn the_slots_say_how_many_they_are() {
        assert_eq!(UploadSlots::new(2).count(), 2);
        assert_eq!(UploadSlots::new(3).count(), 3);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "upload slot 0 published while free")]
    fn publishing_a_free_slot_is_a_violation() {
        let (slots, targets) = two_free();
        slots.publish(0, targets[0].clone());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "upload slot 0 published while demand")]
    fn publishing_a_claimed_slot_is_a_violation() {
        let (slots, targets) = two_free();
        let _claim = now_claim(&slots, GpuLane::Demand).unwrap();
        slots.publish(0, targets[0].clone());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "upload slot 0 released while free")]
    fn releasing_a_free_slot_is_a_violation() {
        let (slots, targets) = two_free();
        slots.release(0, targets[0].clone());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "upload slot 0 taken over while gone")]
    fn taking_over_an_unclaimed_slot_is_a_violation() {
        let (slots, _) = two_free();
        let claim = now_claim(&slots, GpuLane::Demand).unwrap();
        slots.lock().slots[0] = Slot::Gone;
        claim.take_over();
    }
}

/// A processor with two upload slots over `Vec`s, for the loop's and the
/// encode port's tests (#486).
#[cfg(test)]
pub(crate) mod test_slots {
    use super::*;
    use crate::dds::gpu_channel::{GpuTileTiming, PipelinedProcessor};
    use crate::dds::DdsFormat;

    /// Level 0 kept in a `Vec`.
    #[derive(Default)]
    pub(crate) struct VecTarget(pub(crate) Mutex<Vec<u8>>);

    impl UploadTarget for VecTarget {
        fn write(&self, image: &RgbaImage) -> Result<(), DdsError> {
            *self.0.lock().unwrap() = image.as_raw().clone();
            Ok(())
        }
    }

    /// A target whose buffer cannot be written.
    struct FailingTarget;

    impl UploadTarget for FailingTarget {
        fn write(&self, _image: &RgbaImage) -> Result<(), DdsError> {
            Err(DdsError::CompressionFailed(
                "test: the upload buffer is unavailable".to_string(),
            ))
        }
    }

    /// How a tile's level 0 reached the processor.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Level0 {
        /// Written by its caller into a slot; `matches`: the slot held the
        /// tile's image.
        Caller { matches: bool },
        /// Given to the worker with the request.
        Worker,
    }

    /// What [`SlottedProcessor`] did, by the tile's width.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Step {
        Begin(u32),
        Finish(u32),
        Abandon(u32),
    }

    /// Depth two, a slot per tile in flight: records how each tile's level
    /// 0 arrived and each begin, finish and abandon by the tile's width,
    /// publishes a slot again when its tile is finished or abandoned, and
    /// leaves the payload zeros.
    pub(crate) struct SlottedProcessor {
        slots: Arc<UploadSlots>,
        targets: [Arc<VecTarget>; 2],
        seen: Arc<Mutex<Vec<Level0>>>,
        steps: Arc<Mutex<Vec<Step>>>,
        /// The width of the tile begun on each slot.
        widths: [u32; 2],
        /// Each finish reports its tile's width on the first handle, then
        /// waits for a message on the second (a dropped sender lets every
        /// finish through).
        finish_gate: Option<(
            tokio::sync::mpsc::UnboundedSender<u32>,
            std::sync::mpsc::Receiver<()>,
        )>,
        publishing: Publishing,
        abandon_panics: bool,
        /// Publishes targets whose `write` fails.
        failing_writes: bool,
        /// Called at the start of each `finish`.
        on_finish: Option<Box<dyn Fn() + Send>>,
        /// For the first `begin`: told when it is entered, then held until
        /// released.
        begin_gate: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
        /// Called when dropped, before `dropped` is set.
        on_drop: Option<Box<dyn FnOnce() + Send>>,
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    /// What `publish_slots` does.
    #[derive(Clone, Copy)]
    pub(crate) enum Publishing {
        Works,
        Fails,
        Panics,
    }

    impl Drop for SlottedProcessor {
        fn drop(&mut self) {
            if let Some(f) = self.on_drop.take() {
                f();
            }
            self.dropped
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl SlottedProcessor {
        pub(crate) fn new() -> Self {
            Self {
                slots: UploadSlots::new(2),
                targets: Default::default(),
                seen: Arc::default(),
                steps: Arc::default(),
                widths: [0; 2],
                finish_gate: None,
                publishing: Publishing::Works,
                abandon_panics: false,
                failing_writes: false,
                on_finish: None,
                begin_gate: None,
                on_drop: None,
                dropped: Arc::default(),
            }
        }

        /// What `publish_slots` does.
        pub(crate) fn publishing(mut self, publishing: Publishing) -> Self {
            self.publishing = publishing;
            self
        }

        /// `abandon` panics (outside every `catch_unwind` of the loop).
        pub(crate) fn abandon_panics(mut self) -> Self {
            self.abandon_panics = true;
            self
        }

        /// Publishes targets whose `write` returns an error.
        pub(crate) fn failing_writes(mut self) -> Self {
            self.failing_writes = true;
            self
        }

        /// Runs `f` when the processor is dropped, before
        /// [`dropped`](Self::dropped) is set: a slow drop, as a GPU device's
        /// can be.
        pub(crate) fn on_drop(mut self, f: impl FnOnce() + Send + 'static) -> Self {
            self.on_drop = Some(Box::new(f));
            self
        }

        /// Runs `f` at the start of every `finish`.
        pub(crate) fn on_finish(mut self, f: impl Fn() + Send + 'static) -> Self {
            self.on_finish = Some(Box::new(f));
            self
        }

        /// The first `begin` sends on the first handle when entered and
        /// waits for the second's send before returning.
        pub(crate) fn gate_first_begin(
            mut self,
        ) -> (
            Self,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            self.begin_gate = Some((entered_tx, release_rx));
            (self, entered_rx, release_tx)
        }

        /// Gated: each finish reports its tile's width as it reaches the
        /// gate (the receiver), then waits for one message on the sender. A
        /// tile at the gate is in flight: begun and not finished.
        pub(crate) fn gate_finishes(
            mut self,
        ) -> (
            Self,
            std::sync::mpsc::Sender<()>,
            tokio::sync::mpsc::UnboundedReceiver<u32>,
        ) {
            let (open, gate) = std::sync::mpsc::channel();
            let (finishing, reached) = tokio::sync::mpsc::unbounded_channel();
            self.finish_gate = Some((finishing, gate));
            (self, open, reached)
        }

        /// Each begin, finish and abandon, in order, by the tile's width.
        pub(crate) fn steps(&self) -> Arc<Mutex<Vec<Step>>> {
            Arc::clone(&self.steps)
        }

        /// Whether the processor has been dropped (not leaked).
        pub(crate) fn dropped(&self) -> Arc<std::sync::atomic::AtomicBool> {
            Arc::clone(&self.dropped)
        }

        fn pass_gate(&mut self) {
            if let Some((entered, release)) = self.begin_gate.take() {
                let _ = entered.send(());
                let _ = release.recv();
            }
        }

        /// How each tile's level 0 arrived, in order.
        pub(crate) fn seen(&self) -> Arc<Mutex<Vec<Level0>>> {
            Arc::clone(&self.seen)
        }

        fn republish(&self, index: usize) {
            let target: Arc<dyn UploadTarget> = if self.failing_writes {
                Arc::new(FailingTarget)
            } else {
                self.targets[index].clone()
            };
            self.slots.publish(index, target);
        }
    }

    impl PipelinedProcessor for SlottedProcessor {
        type InFlight = Option<usize>;
        const DEPTH: usize = 2;

        fn begin(
            &mut self,
            image: &RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _payload_len: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
        ) -> Result<Option<usize>, DdsError> {
            self.pass_gate();
            self.seen.lock().unwrap().push(Level0::Worker);
            self.steps.lock().unwrap().push(Step::Begin(image.width()));
            Ok(None)
        }

        fn begin_written(
            &mut self,
            slot: SlotClaim,
            image: &RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _payload_len: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
        ) -> Result<Option<usize>, DdsError> {
            self.pass_gate();
            let index = slot.take_over();
            let matches = *self.targets[index].0.lock().unwrap() == *image.as_raw();
            self.seen.lock().unwrap().push(Level0::Caller { matches });
            self.widths[index] = image.width();
            self.steps.lock().unwrap().push(Step::Begin(image.width()));
            Ok(Some(index))
        }

        fn finish(
            &mut self,
            tile: Option<usize>,
            image: RgbaImage,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
            _payload: &mut [u8],
        ) -> Result<(), DdsError> {
            if let Some(f) = &self.on_finish {
                f();
            }
            if let Some((finishing, gate)) = &self.finish_gate {
                let _ = finishing.send(image.width());
                let _ = gate.recv();
            }
            self.steps.lock().unwrap().push(Step::Finish(image.width()));
            if let Some(index) = tile {
                self.republish(index);
            }
            Ok(())
        }

        fn abandon(&mut self, tile: Option<usize>) {
            assert!(!self.abandon_panics, "test: abandon panicked");
            if let Some(index) = tile {
                self.steps
                    .lock()
                    .unwrap()
                    .push(Step::Abandon(self.widths[index]));
                self.republish(index);
            }
        }

        fn upload_slots(&self) -> Option<Arc<UploadSlots>> {
            Some(Arc::clone(&self.slots))
        }

        fn publish_slots(&mut self) -> Result<(), DdsError> {
            match self.publishing {
                Publishing::Works => {}
                Publishing::Fails => {
                    return Err(DdsError::CompressionFailed("test: no slots".to_string()))
                }
                Publishing::Panics => panic!("test: publishing panicked"),
            }
            self.republish(0);
            self.republish(1);
            Ok(())
        }
    }
}
