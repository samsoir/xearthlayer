//! Upload slots (#486): where a caller writes its tile's level 0 for the
//! GPU, on its own thread, under the CPU permit it holds, so the GPU worker
//! only records and submits.
//!
//! A slot is one of the worker's resource sets (#425): its persistently
//! mapped upload buffer, behind an [`UploadTarget`]. The worker publishes a
//! slot when the set is free and its buffer mapped; a caller claims it,
//! writes level 0, seals it and sends its request with the claim; the worker
//! takes the slot over with the tile and publishes it again once the tile is
//! finished and the buffer mapped again. A claim dropped unused (the tile
//! went to the CPU, its job was cancelled, the worker handed it back) frees
//! the slot at once: the worker never unmapped it.
//!
//! # Demand first, and prefetch one tile ahead, on loan
//!
//! #421's ordering holds through the claims. A freed slot goes to a demand
//! caller first. Prefetch may hold every slot, but only one of them not yet
//! begun by the worker: the next prefetch tile is written while the one
//! before is on the GPU, so the worker begins it the moment that one
//! finishes, and no prefetch tile is written further ahead than that.
//!
//! Demand sees none of it, by three rules.
//!
//! **Prefetch waits for demand.** Prefetch claims no slot while the unit
//! has a demand tile at all: one whose caller waits for a slot, one whose
//! slot is being written or is sent, or one in flight. A prefetch caller
//! waits in the queue until the last demand tile has finished, so nothing
//! is written ahead while demand tiles arrive, and a demand tile that
//! comes a moment after another finds the free slot free.
//!
//! **The written slot is on loan.** A demand caller that finds no free slot
//! gets the slot of the prefetch tile written ahead.
//!
//! - Written and sent ([`SlotClaim::seal`]): the slot goes to the demand
//!   caller at once, with no wait and without the worker. The prefetch
//!   claim, still in its queued request, is void: it names no slot. The
//!   worker is told ([`LaneState::prefetch_void`]), takes the request as
//!   soon as it is between tiles, finds its claim void
//!   ([`SlotClaim::secure`]) and answers the tile as yielded; its caller
//!   claims again.
//! - Granted and not yet sealed: a slot cannot change hands under a write,
//!   so the demand caller waits for the write at most. The prefetch claim
//!   is given up before its write if it has not started
//!   ([`SlotClaim::recalled`]), and refused at its seal otherwise; either
//!   way its caller drops it, the demand caller gets the slot, and the
//!   prefetch caller claims again.
//!
//! The claim of a queued prefetch request whose caller left (its job was
//! cancelled, its future dropped) is void in the same way
//! ([`SentSlot::caller_left`]): its slot is free at once, and the worker
//! takes the request to drop it.
//!
//! **The worker holds.** The slots publish what the worker acts on
//! ([`UploadSlots::lanes`], [`LaneState`]). While a demand tile is coming
//! (its caller waits for a slot, or holds one the worker has not begun)
//! the worker begins no prefetch tile (`gpu_channel`), and it is woken
//! when that changes, also when the demand tile never comes (its claim
//! dropped, its caller gone, the slots closed).
//!
//! No prefetch claim is granted while a void claim is still in its queued
//! request, so a lane's channel never holds more requests than there are
//! slots, and the queued prefetch request the worker is told of is the void
//! one. A slot the worker has secured or taken over is never taken back:
//! the prefetch tile in flight is not touched. So a demand tile waits behind
//! one prefetch tile at most, and it is written meanwhile.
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

use super::gpu_channel::{HangRule, SharedClock};
use super::lane::GpuLane;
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
    /// Claimed by a caller of this lane, whose [`SlotClaim`] has the memory:
    /// being written by its caller, or secured by the worker, which is
    /// about to begin its tile.
    Claimed(GpuLane),
    /// Written and sent ([`SlotClaim::seal`]): its claim is in a queued
    /// request, nobody writes it, and the table keeps the memory, so a sent
    /// prefetch slot can go to a demand caller at once.
    Sent {
        lane: GpuLane,
        target: Arc<dyn UploadTarget>,
    },
    /// Taken over by the worker with the tile of a caller of this lane, until
    /// the worker publishes it again: the tile is begun.
    TakenOver(GpuLane),
}

impl Slot {
    /// The state's name: `gone`, `free`, `demand` or `prefetch` (the lane
    /// that claimed it), `demand sent` or `prefetch sent` (written and
    /// sent), `demand begun` or `prefetch begun` (taken over).
    fn name(&self) -> &'static str {
        match self {
            Slot::Gone => "gone",
            Slot::Free(_) => "free",
            Slot::Claimed(GpuLane::Demand) => "demand",
            Slot::Claimed(GpuLane::Prefetch) => "prefetch",
            Slot::Sent {
                lane: GpuLane::Demand,
                ..
            } => "demand sent",
            Slot::Sent {
                lane: GpuLane::Prefetch,
                ..
            } => "prefetch sent",
            Slot::TakenOver(GpuLane::Demand) => "demand begun",
            Slot::TakenOver(GpuLane::Prefetch) => "prefetch begun",
        }
    }

    /// Whether a caller of `lane` holds it, written or not, sent or not,
    /// and the worker has not begun its tile.
    fn held_for(&self, lane: GpuLane) -> bool {
        matches!(self, Slot::Claimed(by) | Slot::Sent { lane: by, .. } if *by == lane)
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

/// A prefetch tile's slot went to a demand tile ([`SlotClaim::secure`]):
/// the tile was not begun, and its caller claims a slot again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Yielded;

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
    /// How many times each slot changed hands: granted to a caller, or
    /// taken back from a queued request whose caller left. A claim carries
    /// the count of its own grant, and names its slot only while the two
    /// agree; after that it is void.
    turns: Vec<u64>,
    /// Void claims still in a queued prefetch request: a sent prefetch slot
    /// that went to a demand caller, or whose caller left. While there is
    /// one, no prefetch claim is granted.
    void: usize,
    /// By lane (`GpuLane::index`), oldest first.
    waiting: [VecDeque<Waiter>; 2],
    /// The next waiter's id.
    next_waiter: u64,
    closed: Option<String>,
    /// `None` until the worker gives it: no wait is judged.
    valve: Option<Valve>,
}

impl Table {
    /// Whether a caller of `lane` may claim a slot now. Demand always.
    /// Prefetch only while no slot is held for a prefetch tile not begun
    /// (one tile written ahead, no more; a slot the worker took over does
    /// not count: its tile is in flight, and the next one is written
    /// meanwhile), the unit has no demand tile ([`demand_present`]: demand
    /// sees nothing of prefetch's writes) and no void claim is still queued
    /// (its request holds a place in the prefetch channel).
    ///
    /// [`demand_present`]: Self::demand_present
    fn allows(&self, lane: GpuLane) -> bool {
        lane == GpuLane::Demand
            || (!self.slots.iter().any(|s| s.held_for(GpuLane::Prefetch))
                && self.void == 0
                && !self.demand_present())
    }

    /// Whether the unit has a demand tile at all: one coming
    /// ([`demand_coming`](Self::demand_coming)) or one in flight. Prefetch
    /// claims nothing meanwhile. A demand tile in flight counts because
    /// the next one often comes a moment later: a prefetch tile written in
    /// that gap would take the free slot, be recalled at its seal, and be
    /// written again in the next gap, once a demand tile, each of which
    /// would wait for the rest of that write.
    fn demand_present(&self) -> bool {
        self.demand_coming()
            || self
                .slots
                .iter()
                .any(|s| matches!(s, Slot::TakenOver(GpuLane::Demand)))
    }

    /// The first free slot, claimed for a caller of `lane`, and its memory.
    fn take_free(&mut self, lane: GpuLane) -> Option<(usize, Arc<dyn UploadTarget>)> {
        let index = self.slots.iter().position(|s| matches!(s, Slot::Free(_)))?;
        match std::mem::replace(&mut self.slots[index], Slot::Claimed(lane)) {
            Slot::Free(target) => {
                self.turns[index] += 1;
                Some((index, target))
            }
            other => {
                self.slots[index] = other;
                None
            }
        }
    }

    /// Whether a prefetch slot is on loan: written and sent, not secured.
    fn has_loan(&self) -> bool {
        self.slots.iter().any(|s| {
            matches!(
                s,
                Slot::Sent {
                    lane: GpuLane::Prefetch,
                    ..
                }
            )
        })
    }

    /// A slot for a caller of `lane` that asks now, claimed, and its
    /// memory: the first free slot, or, for a demand caller, a prefetch
    /// slot on loan. The prefetch claim is then void.
    fn take_for(&mut self, lane: GpuLane) -> Option<(usize, Arc<dyn UploadTarget>)> {
        if let Some(taken) = self.take_free(lane) {
            return Some(taken);
        }
        if lane != GpuLane::Demand {
            return None;
        }
        let index = self.slots.iter().position(|s| {
            matches!(
                s,
                Slot::Sent {
                    lane: GpuLane::Prefetch,
                    ..
                }
            )
        })?;
        match std::mem::replace(&mut self.slots[index], Slot::Claimed(lane)) {
            Slot::Sent { target, .. } => {
                self.void += 1;
                self.turns[index] += 1;
                Some((index, target))
            }
            other => {
                self.slots[index] = other;
                None
            }
        }
    }

    /// What the worker acts on, as the table stands.
    fn lanes(&self) -> LaneState {
        LaneState {
            demand_coming: self.demand_coming(),
            prefetch_void: self.closed.is_none() && self.void > 0,
        }
    }

    /// Whether a demand tile is coming to the worker: a demand caller
    /// waits for a slot, or holds one the worker has not begun (being
    /// written, or sent and queued). Never once the slots are closed: no
    /// tile comes through them any more. The one place this is decided.
    ///
    /// The worker holds its prefetch requests back for a caller that
    /// waits, and that can never be what the caller waits for. Every slot
    /// it can wait on is in flight, held for another demand tile, secured
    /// by the worker for a prefetch tile it is beginning that instant
    /// (which the hold no longer reaches), or held by a prefetch caller
    /// that has not sealed it, who gives it up before or after its write.
    /// A sent prefetch slot it does not wait on: it takes it.
    fn demand_coming(&self) -> bool {
        self.closed.is_none()
            && (!self.waiting[GpuLane::Demand.index()].is_empty()
                || self.slots.iter().any(|s| s.held_for(GpuLane::Demand)))
    }

    /// Whether a prefetch claim not yet sealed gives its slot up, before
    /// its write or at its seal: a demand caller waits for one.
    fn recalls(&self, lane: GpuLane) -> bool {
        lane == GpuLane::Prefetch && !self.waiting[GpuLane::Demand.index()].is_empty()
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

/// What the worker acts on, of its upload slots (#486).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaneState {
    /// A demand tile is coming: a demand caller waits for a slot, or holds
    /// one the worker has not begun. The worker begins no prefetch tile
    /// meanwhile.
    pub demand_coming: bool,
    /// A queued prefetch request's claim is void: its slot went to a demand
    /// caller, or its caller left. The worker takes that request now,
    /// whatever else it holds back, to answer or drop it: it will not be
    /// begun. No prefetch claim is granted while this is set, so the
    /// request is the only one of its lane that holds a claim.
    pub prefetch_void: bool,
}

/// The table, locked. When the lock is given up, what the worker acts on
/// is published if it changed: every change to the table is made through
/// this guard, so no path can leave the worker holding a prefetch tile for
/// a demand tile that is no longer coming, or unaware of a void request.
struct Locked<'a> {
    table: MutexGuard<'a, Table>,
    lanes: &'a watch::Sender<LaneState>,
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
        let now = self.table.lanes();
        self.lanes
            .send_if_modified(|was| std::mem::replace(was, now) != now);
    }
}

/// A GPU unit's upload slots, shared by its worker and its callers.
pub struct UploadSlots {
    table: Mutex<Table>,
    /// What the worker acts on ([`Table::lanes`]), for it to read and to
    /// wait on.
    lanes: watch::Sender<LaneState>,
}

impl UploadSlots {
    /// `count` slots, none published yet: claims wait for the worker.
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            table: Mutex::new(Table {
                slots: (0..count).map(|_| Slot::Gone).collect(),
                turns: vec![0; count],
                void: 0,
                waiting: Default::default(),
                next_waiter: 0,
                closed: None,
                valve: None,
            }),
            lanes: watch::Sender::new(LaneState::default()),
        })
    }

    fn lock(&self) -> Locked<'_> {
        Locked {
            table: self.table.lock().unwrap_or_else(PoisonError::into_inner),
            lanes: &self.lanes,
        }
    }

    /// How many slots there are: the most requests that can hold one, so
    /// what each of the worker's channels must hold.
    pub fn count(&self) -> usize {
        self.lock().slots.len()
    }

    /// What the worker acts on ([`LaneState`]): whether a demand tile is
    /// coming, and whether a queued prefetch request's claim is void. The
    /// worker reads it before each take and each begin and waits on the
    /// receiver's change, which every way the answer can change reaches: a
    /// claim, a claim dropped unused, a tile begun, a waiter gone, a caller
    /// that left its queued request, the close.
    pub fn lanes(&self) -> watch::Receiver<LaneState> {
        self.lanes.subscribe()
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
    /// start of its wait for the GPU): at once when the lane allows it and
    /// a slot is free, or, for a demand caller, on loan to a prefetch tile
    /// written and sent; else after the callers before it.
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
                if let Some((index, target)) = table.take_for(lane) {
                    return Ok(self.granted(&table, index, lane, target, asked_at, false));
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

    /// The claim of slot `index`, just granted to a caller of `lane`,
    /// which `waited` in the queue for it or got it as it asked.
    fn granted(
        self: &Arc<Self>,
        table: &Table,
        index: usize,
        lane: GpuLane,
        target: Arc<dyn UploadTarget>,
        asked_at: Instant,
        waited: bool,
    ) -> SlotClaim {
        SlotClaim {
            slots: Arc::clone(self),
            index,
            lane,
            turn: table.turns[index],
            hold: Hold::Writing(target),
            asked_at,
            waited,
        }
    }

    /// The caller named `id` stopped waiting for a slot of `lane` before it
    /// was answered: it is out of the queue, so it no longer counts as a
    /// demand tile coming, and a prefetch caller it kept waiting may claim.
    fn leave(self: &Arc<Self>, lane: GpuLane, id: u64) {
        let mut table = self.lock();
        table.waiting[lane.index()].retain(|waiter| waiter.id != id);
        self.serve(&mut table);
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

    /// A claim dropped before the worker took its slot over. `written`:
    /// the memory of a claim not sealed; a sealed claim's is the table's.
    /// The slot is free again, unless the claim is void: then only the
    /// void claim is gone, and prefetch may claim again.
    fn release(self: &Arc<Self>, index: usize, turn: u64, written: Option<Arc<dyn UploadTarget>>) {
        let mut table = self.lock();
        if table.turns[index] != turn {
            debug_assert!(written.is_none(), "only a sent claim is made void");
            table.void = table.void.saturating_sub(1);
            self.serve(&mut table);
            return;
        }
        let target = match (written, &table.slots[index]) {
            (Some(target), Slot::Claimed(_)) => target,
            (None, Slot::Sent { target, .. }) => Arc::clone(target),
            _ => {
                debug_assert!(
                    false,
                    "upload slot {index} released while {}",
                    table.slots[index].name()
                );
                return;
            }
        };
        self.make_free(&mut table, index, target);
    }

    /// The caller of the queued request that holds the claim of slot
    /// `index` made at `turn` left it (its job was cancelled). A prefetch
    /// slot is free at once and its claim void, so the worker is told to
    /// take the request and drop it; the slot does not wait in the channel
    /// with it. Nothing for a claim the worker already has, a void one, or
    /// a demand slot, whose request the worker takes before any other.
    fn caller_left(self: &Arc<Self>, index: usize, turn: u64) {
        let mut table = self.lock();
        let on_loan = matches!(
            table.slots[index],
            Slot::Sent {
                lane: GpuLane::Prefetch,
                ..
            }
        );
        if table.turns[index] != turn || !on_loan {
            return;
        }
        if let Slot::Sent { target, .. } = std::mem::replace(&mut table.slots[index], Slot::Gone) {
            table.turns[index] += 1;
            table.void += 1;
            self.make_free(&mut table, index, target);
        }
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

    /// Hands free slots to the waiters: the oldest demand caller first,
    /// then the oldest prefetch caller the lane rule allows. A waiter the
    /// valve refuses is answered without a slot, and a waiter that left
    /// gives the slot to the next. Called after every change that can free
    /// a slot or let prefetch claim.
    ///
    /// Only free slots: a loan is taken by a demand caller as it asks
    /// ([`Table::take_for`]), never handed to one that waits. A demand
    /// caller waits only when no prefetch slot is on loan, and none is
    /// sealed while one waits, so the two never coexist (asserted). A
    /// waiter refused or gone therefore leaves nothing to undo but the
    /// slot's state: no claim was made void for it.
    fn serve(self: &Arc<Self>, table: &mut Table) {
        if table.closed.is_some() {
            return;
        }
        debug_assert!(
            table.waiting[GpuLane::Demand.index()].is_empty() || !table.has_loan(),
            "a demand caller waits while a prefetch slot is on loan"
        );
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
            let claim = self.granted(table, index, lane, target, waiter.asked_at, true);
            if let Err(Ok(mut unsent)) = waiter.answer.send(Ok(claim)) {
                // The caller left: its slot goes to the next waiter. Taken
                // out of the claim first, so its drop does not lock the table.
                if let Hold::Writing(target) = std::mem::replace(&mut unsent.hold, Hold::Gone) {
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

    /// How many callers of `lane` wait for a slot, for tests.
    #[cfg(test)]
    pub(crate) fn waiters(&self, lane: GpuLane) -> usize {
        self.lock().waiting[lane.index()].len()
    }
}

/// A caller in the queue for a slot: dropped before its answer came (its
/// job was cancelled), it leaves the queue.
struct Waiting<'a> {
    slots: &'a Arc<UploadSlots>,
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

/// What a [`SlotClaim`] still has of its slot.
enum Hold {
    /// The slot's memory: its caller writes it, or the worker has secured
    /// it and is about to begin its tile.
    Writing(Arc<dyn UploadTarget>),
    /// Sealed: written and sent. The table has the memory.
    Sent,
    /// Nothing: the worker took the slot over, or the claim was answered as
    /// yielded. The drop frees nothing.
    Gone,
}

/// A caller's slot: write level 0 into it, seal it, then send it with the
/// request. Dropped before the worker takes it over, it is free again.
pub struct SlotClaim {
    slots: Arc<UploadSlots>,
    index: usize,
    lane: GpuLane,
    /// The slot's turn when it was claimed ([`Table::turns`]): the claim
    /// names the slot while the slot is still at this turn.
    turn: u64,
    hold: Hold,
    asked_at: Instant,
    /// Whether its caller waited in the queue for it.
    waited: bool,
}

/// A sent claim, as the caller that sent it knows it once the claim is in
/// its queued request ([`SlotClaim::sent`]).
pub struct SentSlot {
    slots: Arc<UploadSlots>,
    index: usize,
    turn: u64,
}

impl SentSlot {
    /// The caller left its queued request (its job was cancelled, or its
    /// future dropped): a prefetch slot is free at once, and the worker is
    /// told to take the request and drop it.
    pub fn caller_left(&self) {
        self.slots.caller_left(self.index, self.turn);
    }
}

impl SlotClaim {
    /// Tests only: the slot, the worker's resource set. The worker learns
    /// it when it takes the slot over ([`take_over`](Self::take_over)).
    #[cfg(test)]
    pub(crate) fn index(&self) -> usize {
        self.index
    }

    /// Tests only: the lane it was claimed for.
    #[cfg(test)]
    pub(crate) fn lane(&self) -> GpuLane {
        self.lane
    }

    /// When its caller asked: the start of the tile's wait for the GPU,
    /// which the queue-age valve judges (#420).
    pub fn asked_at(&self) -> Instant {
        self.asked_at
    }

    /// Whether its caller waited in the queue for the slot. A claim granted
    /// as its caller asked has `asked_at` as the instant of its grant, so
    /// the time to the worker taking its request is the caller's write and
    /// hand-off alone (`H`, #475).
    pub fn waited(&self) -> bool {
        self.waited
    }

    /// Whether the slot is wanted back before it is written: a prefetch
    /// claim while a demand caller waits for a slot. Its caller drops it
    /// without writing, which gives the slot to that demand caller, and
    /// claims again. [`seal`](Self::seal) asks the same after the write.
    pub fn recalled(&self) -> bool {
        matches!(self.hold, Hold::Writing(_)) && self.slots.lock().recalls(self.lane)
    }

    /// The claim as its caller knows it after sending it: what the caller
    /// keeps to say it left the queued request.
    pub fn sent(&self) -> SentSlot {
        SentSlot {
            slots: Arc::clone(&self.slots),
            index: self.index,
            turn: self.turn,
        }
    }

    /// Writes `image` as level 0. CPU work: run it on a blocking thread.
    pub fn write(&self, image: &RgbaImage) -> Result<(), DdsError> {
        match &self.hold {
            Hold::Writing(target) => target.write(image),
            Hold::Sent | Hold::Gone => Err(DdsError::CompressionFailed(
                "the upload slot was already sent".to_string(),
            )),
        }
    }

    /// Seals the slot before its request is sent: it is written, and is not
    /// written again. `false` for a prefetch claim while a demand caller
    /// waits for a slot: the claim is not sealed and must not be sent; its
    /// caller drops it, which gives the slot to that demand caller, and
    /// claims again.
    ///
    /// A sealed prefetch slot is on loan until the worker secures it
    /// ([`secure`](Self::secure)): a demand caller that finds no free slot
    /// gets it, and this claim is then void.
    #[must_use = "a claim that is not sealed must not be sent"]
    pub fn seal(&mut self) -> bool {
        if !matches!(self.hold, Hold::Writing(_)) {
            return matches!(self.hold, Hold::Sent);
        }
        let slots = Arc::clone(&self.slots);
        let mut table = slots.lock();
        if table.recalls(self.lane) {
            return false;
        }
        if let Hold::Writing(target) = std::mem::replace(&mut self.hold, Hold::Sent) {
            debug_assert!(
                matches!(table.slots[self.index], Slot::Claimed(_)),
                "upload slot {} sealed while {}",
                self.index,
                table.slots[self.index].name()
            );
            table.slots[self.index] = Slot::Sent {
                lane: self.lane,
                target,
            };
        }
        true
    }

    /// The worker, about to begin the tile: from here the slot cannot go
    /// to a demand caller, and the claim has its memory again.
    ///
    /// # Errors
    ///
    /// [`Yielded`]: the claim is void, its slot already went to a demand
    /// caller. The tile is not begun; its caller claims a slot again.
    pub fn secure(mut self) -> Result<Self, Yielded> {
        if !matches!(self.hold, Hold::Sent) {
            return Ok(self);
        }
        let slots = Arc::clone(&self.slots);
        let mut table = slots.lock();
        if table.turns[self.index] != self.turn {
            self.hold = Hold::Gone;
            table.void = table.void.saturating_sub(1);
            slots.serve(&mut table);
            return Err(Yielded);
        }
        match std::mem::replace(&mut table.slots[self.index], Slot::Claimed(self.lane)) {
            Slot::Sent { target, .. } => self.hold = Hold::Writing(target),
            other => {
                debug_assert!(
                    false,
                    "upload slot {} secured while {}",
                    self.index,
                    other.name()
                );
                table.slots[self.index] = other;
            }
        }
        drop(table);
        Ok(self)
    }

    /// The worker takes the slot with its tile, which is begun: it stays
    /// held until the worker publishes it again, not freed by this claim. A
    /// prefetch tile begun makes room for the next prefetch claim. The
    /// claim of a sent slot must be [`secure`](Self::secure)d first.
    pub fn take_over(mut self) -> usize {
        self.hold = Hold::Gone;
        let slots = Arc::clone(&self.slots);
        let mut table = slots.lock();
        debug_assert!(
            table.turns[self.index] == self.turn
                && matches!(table.slots[self.index], Slot::Claimed(_)),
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
        match std::mem::replace(&mut self.hold, Hold::Gone) {
            Hold::Writing(target) => self.slots.release(self.index, self.turn, Some(target)),
            Hold::Sent => self.slots.release(self.index, self.turn, None),
            Hold::Gone => {}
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
            // A prefetch tile in flight, and a demand claim: once that is
            // dropped the unit has no demand tile, so a prefetch waiter may
            // claim.
            now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
            let a = now_claim(&slots, GpuLane::Demand).unwrap();
            let mut older = Box::pin(slots.claim(lane, Instant::now()));
            assert!((&mut older).now_or_never().is_none());
            let mut younger = Box::pin(slots.claim(lane, Instant::now()));
            assert!((&mut younger).now_or_never().is_none());
            drop(a);
            assert!(
                (&mut younger).now_or_never().is_none(),
                "{lane:?}: the younger waits"
            );
            assert_eq!(older.now_or_never().unwrap().unwrap().index(), 1);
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

    /// Whether a demand tile is coming now, and whether what the slots say
    /// changed since the receiver was last read.
    fn coming(rx: &mut watch::Receiver<LaneState>) -> (bool, bool) {
        let changed = rx.has_changed().expect("the slots are alive");
        (rx.borrow_and_update().demand_coming, changed)
    }

    /// Whether a queued prefetch request's claim is void now.
    fn void(slots: &Arc<UploadSlots>) -> bool {
        slots.lanes().borrow().prefetch_void
    }

    /// Catches: a demand claim that is being written, or was sent and is
    /// not begun, not counted (the worker would begin a prefetch tile ahead
    /// of it), and a begun demand tile still counted (the worker would hold
    /// the prefetch tile behind it for good).
    #[test]
    fn a_demand_tile_is_coming_from_its_claim_until_the_worker_begins_it() {
        let (slots, _) = two_free();
        let mut rx = slots.lanes();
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
        let mut rx = slots.lanes();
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
        let mut rx = slots.lanes();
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

    /// One slot, held by a prefetch tile the worker has not begun: a demand
    /// caller never waits on the worker beginning that tile. Sent, the
    /// slot is the demand caller's at once; still being written, it is
    /// given up at its seal. Catches: the worker holding the prefetch tile
    /// for a demand caller that waits for the tile's slot (each waiting
    /// for the other).
    #[test]
    fn with_one_slot_a_demand_caller_never_waits_for_the_worker() {
        let slots = UploadSlots::new(1);
        slots.publish(0, Arc::new(VecTarget::default()));
        let mut rx = slots.lanes();

        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(sent.seal());
        let demand = now_claim(&slots, GpuLane::Demand).expect("the sent slot, at once");
        assert_eq!(slots.states(), vec!["demand"]);
        assert_eq!(coming(&mut rx), (true, true));
        assert_eq!(sent.secure().unwrap_err(), Yielded);
        demand.take_over();
        slots.publish(0, Arc::new(VecTarget::default()));

        let mut writing = now_claim(&slots, GpuLane::Prefetch).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!(
            (&mut waiter).now_or_never().is_none(),
            "it is being written"
        );
        assert!(!writing.seal(), "given up at its seal");
        drop(writing);
        assert_eq!(waiter.now_or_never().expect("served").unwrap().index(), 0);
    }

    /// Catches: a waiter served and then dropped, whose claim is freed by
    /// its drop, leaving a demand tile coming.
    #[test]
    fn a_demand_waiter_served_and_then_dropped_is_no_longer_coming() {
        let (slots, _) = two_free();
        let mut rx = slots.lanes();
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
        let mut rx = slots.lanes();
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
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let a = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut waiter = Box::pin(slots.claim(GpuLane::Prefetch, clock.now()));
        assert!((&mut waiter).now_or_never().is_none());
        clock.advance(RULE.deadline * 10);
        drop(a);
        assert_eq!(waiter.now_or_never().unwrap().unwrap().index(), 1);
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

    // ---------------------------------------------------------------------
    // Prefetch waits for demand, and its written slot is on loan
    // ---------------------------------------------------------------------

    /// Catches: a prefetch tile written ahead while demand tiles arrive,
    /// which a demand caller would then have to take back, again and again
    /// through a burst.
    #[test]
    fn prefetch_claims_no_slot_while_the_unit_has_a_demand_tile() {
        let (slots, targets) = two_free();
        let demand = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut prefetch = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!(
            (&mut prefetch).now_or_never().is_none(),
            "a slot is free, but a demand tile is coming"
        );
        let index = demand.take_over();
        assert!(
            (&mut prefetch).now_or_never().is_none(),
            "a slot is free, but a demand tile is in flight"
        );
        slots.publish(index, targets[index].clone());
        let claim = prefetch.now_or_never().expect("served").unwrap();
        assert_eq!(claim.lane(), GpuLane::Prefetch);
    }

    /// The paced run, at the table: a demand tile in flight, the other slot
    /// free, a prefetch caller waiting. The next demand tile finds the free
    /// slot free. Catches: the prefetch caller given the slot in the gap
    /// (the demand tile would wait for its write, and the prefetch tile be
    /// recalled at its seal, once a demand tile).
    #[test]
    fn the_free_slot_is_kept_for_the_next_demand_tile_while_one_is_in_flight() {
        let (slots, targets) = two_free();
        let mut rx = slots.lanes();
        let first = now_claim(&slots, GpuLane::Demand).unwrap().take_over();
        assert_eq!(coming(&mut rx), (false, true), "begun: not coming");
        let mut prefetch = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut prefetch).now_or_never().is_none());
        let second = now_claim(&slots, GpuLane::Demand).expect("the free slot, at once");
        assert_eq!(second.index(), 1);
        slots.publish(first, targets[first].clone());
        assert!(
            (&mut prefetch).now_or_never().is_none(),
            "the second demand tile is coming"
        );
        let second = second.take_over();
        assert!((&mut prefetch).now_or_never().is_none(), "and in flight");
        slots.publish(second, targets[second].clone());
        assert!(prefetch
            .now_or_never()
            .expect("the last one finished")
            .is_ok());
    }

    /// Catches: a prefetch caller kept waiting when the demand tile it
    /// waited for never comes (a demand claim dropped, a demand waiter
    /// gone): no slot is freed by either, so nothing else would serve it.
    #[test]
    fn a_prefetch_waiter_is_served_when_the_demand_tile_stops_coming() {
        let (slots, _) = two_free();
        let demand = now_claim(&slots, GpuLane::Demand).unwrap();
        let mut prefetch = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut prefetch).now_or_never().is_none());
        drop(demand);
        assert_eq!(prefetch.now_or_never().expect("served").unwrap().index(), 0);

        // The same when what is coming is a caller waiting for a slot: a
        // prefetch tile in flight and one being written hold both slots.
        let (slots, _) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let writing = now_claim(&slots, GpuLane::Prefetch).unwrap();
        let mut demand = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut demand).now_or_never().is_none());
        drop(writing);
        let served = demand.now_or_never().expect("demand first").unwrap();
        let mut prefetch = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        let mut waiting = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut prefetch).now_or_never().is_none());
        assert!((&mut waiting).now_or_never().is_none());
        drop(served);
        let served = waiting.now_or_never().expect("demand first").unwrap();
        assert!((&mut prefetch).now_or_never().is_none());
        // One slot is in flight for prefetch, the other the demand
        // caller's: when that caller goes, the prefetch caller is served.
        drop(served);
        assert!(prefetch.now_or_never().expect("served").is_ok());
    }

    /// The loan (R2): with one prefetch tile in flight and one written and
    /// sent, a demand caller gets the sent one's slot at once, and may
    /// write it; the prefetch claim names nothing, frees nothing when it
    /// is dropped, and is answered as yielded when the worker comes to it.
    /// Catches: the demand caller made to wait for the tile in flight
    /// before it can write, and the yielded claim freeing or taking over
    /// the demand caller's slot.
    #[test]
    fn a_sent_prefetch_slot_goes_to_a_demand_caller_at_once() {
        let (slots, targets) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut ahead = now_claim(&slots, GpuLane::Prefetch).unwrap();
        ahead.write(&RgbaImage::new(1, 1)).unwrap();
        assert!(ahead.seal(), "no demand caller waits");
        assert_eq!(slots.states(), vec!["prefetch begun", "prefetch sent"]);
        assert!(ahead.write(&RgbaImage::new(1, 1)).is_err(), "sealed");

        let demand = now_claim(&slots, GpuLane::Demand).expect("at once");
        assert_eq!(demand.index(), 1);
        assert_eq!(slots.states(), vec!["prefetch begun", "demand"]);
        demand.write(&RgbaImage::new(2, 1)).unwrap();
        assert_eq!(targets[1].0.lock().unwrap().len(), 8, "the same memory");

        assert!(void(&slots), "the worker is told to take the request");
        assert_eq!(ahead.secure().unwrap_err(), Yielded);
        assert!(!void(&slots));
        assert_eq!(slots.states(), vec!["prefetch begun", "demand"]);
        drop(demand);
        assert_eq!(slots.states(), vec!["prefetch begun", "free"]);
    }

    /// Catches: a yielded claim dropped in its request (its job cancelled,
    /// the queue drained) freeing the slot the demand caller now holds.
    #[test]
    fn a_yielded_claim_dropped_frees_nothing() {
        let (slots, _) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut ahead = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(ahead.seal());
        let demand = now_claim(&slots, GpuLane::Demand).expect("at once");
        drop(ahead);
        assert!(!void(&slots), "the void claim is gone");
        assert_eq!(slots.states(), vec!["prefetch begun", "demand"]);
        demand.write(&RgbaImage::new(1, 1)).unwrap();
        assert_eq!(demand.take_over(), 1);
    }

    /// Catches: a second prefetch tile written and sent while the yielded
    /// one's request is still queued: the prefetch channel, which holds one
    /// request per slot, would then be asked for more.
    #[test]
    fn prefetch_claims_no_slot_while_a_yielded_claim_is_still_queued() {
        let (slots, targets) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut ahead = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(ahead.seal());
        let loan = now_claim(&slots, GpuLane::Demand)
            .expect("at once")
            .take_over();
        slots.publish(0, targets[0].clone());
        slots.publish(loan, targets[loan].clone());
        let mut next = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!(
            (&mut next).now_or_never().is_none(),
            "no demand tile is left and both slots are free, but the yielded claim is queued"
        );
        assert_eq!(ahead.secure().unwrap_err(), Yielded);
        assert_eq!(next.now_or_never().expect("served").unwrap().index(), 0);

        // The same when the yielded claim is dropped unanswered.
        let (slots, targets) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut ahead = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(ahead.seal());
        let loan = now_claim(&slots, GpuLane::Demand)
            .expect("at once")
            .take_over();
        slots.publish(0, targets[0].clone());
        slots.publish(loan, targets[loan].clone());
        let mut next = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut next).now_or_never().is_none());
        drop(ahead);
        assert!(next.now_or_never().expect("served").is_ok());
    }

    /// A queued prefetch request whose caller left (its job was cancelled)
    /// gives its slot up at once: the slot is free, the claim in the
    /// request void, and the worker is told to take the request. Catches:
    /// the slot kept in the channel with a request nobody waits for, for
    /// as long as the worker holds prefetch back.
    #[test]
    fn a_sent_prefetch_slot_is_free_at_once_when_its_caller_leaves() {
        let (slots, _) = two_free();
        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(sent.seal());
        let caller = sent.sent();
        assert_eq!(slots.states(), vec!["prefetch sent", "free"]);
        caller.caller_left();
        assert_eq!(slots.states(), vec!["free", "free"]);
        assert!(void(&slots));
        let mut next = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!(
            (&mut next).now_or_never().is_none(),
            "its request still holds a place in the channel"
        );
        // Told twice, it is one void claim.
        caller.caller_left();
        drop(sent); // the worker took the request and dropped it
        assert!(!void(&slots));
        assert_eq!(slots.states(), vec!["prefetch", "free"]);
        assert!(next.now_or_never().expect("served").is_ok());
    }

    /// Catches: a caller that leaves after the worker has its tile (or
    /// after its slot went to a demand caller) taking the slot away from
    /// whoever holds it now, and a demand slot freed under a request the
    /// worker is about to take.
    #[test]
    fn a_caller_that_left_frees_only_its_own_sent_prefetch_slot() {
        let (slots, targets) = two_free();
        // Secured by the worker: the tile is being begun.
        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(sent.seal());
        let caller = sent.sent();
        let secured = sent.secure().expect("its own");
        caller.caller_left();
        assert_eq!(slots.states(), vec!["prefetch", "free"]);
        let index = secured.take_over();
        caller.caller_left();
        assert_eq!(slots.states(), vec!["prefetch begun", "free"]);
        // Finished, and granted to someone else.
        slots.publish(index, targets[index].clone());
        let other = now_claim(&slots, GpuLane::Demand).unwrap();
        assert_eq!(other.index(), index);
        caller.caller_left();
        assert_eq!(slots.states(), vec!["demand", "free"]);
        assert!(!void(&slots));
        // A demand slot is left to the worker, which takes demand first.
        let mut demand = other;
        assert!(demand.seal());
        demand.sent().caller_left();
        assert_eq!(slots.states(), vec!["demand sent", "free"]);
    }

    /// The loan while the prefetch claim is still being written: the slot
    /// cannot change hands under the write, so the demand caller waits, the
    /// claim is refused at its seal, and its drop gives the demand caller
    /// the slot. Catches: the tile sent all the same (it would be begun
    /// behind the demand tile only after the worker's hold, with the demand
    /// caller still waiting for its slot).
    #[test]
    fn a_prefetch_slot_being_written_is_given_up_at_its_seal() {
        let (slots, _) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut writing = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(!writing.recalled(), "nobody waits for it");
        let mut demand = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut demand).now_or_never().is_none(), "under a write");
        assert!(writing.recalled(), "wanted back, before its write or after");
        writing.write(&RgbaImage::new(1, 1)).unwrap();
        assert!(!writing.seal());
        assert_eq!(slots.states(), vec!["prefetch begun", "prefetch"]);
        drop(writing);
        let demand = demand.now_or_never().expect("served").unwrap();
        assert_eq!(demand.index(), 1);
        // The prefetch caller claims again, and waits for demand.
        let mut again = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut again).now_or_never().is_none());
        demand.take_over();
        assert!(
            (&mut again).now_or_never().is_none(),
            "both slots are in flight"
        );
    }

    /// Catches: a demand claim refused at its seal, or a prefetch claim
    /// refused because a demand tile is merely coming (its caller holds a
    /// slot and waits for none).
    #[test]
    fn a_seal_is_refused_only_for_prefetch_while_a_demand_caller_waits() {
        let (slots, _) = two_free();
        let mut prefetch = now_claim(&slots, GpuLane::Prefetch).unwrap();
        let mut demand = now_claim(&slots, GpuLane::Demand).unwrap();
        assert!(prefetch.seal(), "the demand caller has its slot");
        assert!(demand.seal());
        assert_eq!(slots.states(), vec!["prefetch sent", "demand sent"]);
        // A second demand caller takes the prefetch slot, not the demand one.
        let second = now_claim(&slots, GpuLane::Demand).expect("the loan");
        assert_eq!(second.index(), 0);
        let mut third = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!(
            (&mut third).now_or_never().is_none(),
            "a sent demand slot is not on loan"
        );
        let mut second = second;
        assert!(second.seal(), "a demand claim is sealed whoever waits");
    }

    /// The prefetch tile the worker is about to begin is not touched: a
    /// secured slot is no longer on loan. Catches: a slot taken from under
    /// the worker between its decision to begin the tile and the take-over.
    #[test]
    fn a_secured_slot_is_not_on_loan() {
        let (slots, targets) = two_free();
        now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        sent.write(&RgbaImage::new(1, 1)).unwrap();
        assert!(sent.seal());
        let secured = sent.secure().expect("nobody took it");
        assert_eq!(slots.states(), vec!["prefetch begun", "prefetch"]);
        let mut demand = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut demand).now_or_never().is_none());
        assert_eq!(secured.take_over(), 1);
        assert_eq!(slots.states(), vec!["prefetch begun", "prefetch begun"]);
        slots.publish(0, targets[0].clone());
        assert_eq!(demand.now_or_never().expect("served").unwrap().index(), 0);
    }

    /// A sent claim dropped (its request skipped or drained) frees its
    /// slot, and one secured and dropped (a processor without slots) too.
    #[test]
    fn a_sent_claim_dropped_frees_its_slot() {
        let (slots, _) = two_free();
        let mut sent = now_claim(&slots, GpuLane::Demand).unwrap();
        assert!(sent.seal());
        assert_eq!(slots.states(), vec!["demand sent", "free"]);
        drop(sent);
        assert_eq!(slots.states(), vec!["free", "free"]);
        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(sent.seal());
        drop(sent.secure().expect("its own"));
        assert_eq!(slots.states(), vec!["free", "free"]);
    }

    /// Catches: a sent slot left behind by the close.
    #[test]
    fn a_sent_claim_dropped_after_the_close_is_gone() {
        let (slots, _) = two_free();
        let mut sent = now_claim(&slots, GpuLane::Prefetch).unwrap();
        assert!(sent.seal());
        slots.close("stopped");
        assert_eq!(slots.states(), vec!["prefetch sent", "gone"]);
        drop(sent);
        assert_eq!(slots.states(), vec!["gone", "gone"]);
    }

    /// Catches: a demand claim recalled, a sealed claim recalled (it is
    /// lent at once instead), and a claim's wait for its slot not told
    /// from a grant as it asked.
    #[test]
    fn a_claim_says_whether_it_waited_and_only_prefetch_is_recalled() {
        let (slots, _) = two_free();
        let first = now_claim(&slots, GpuLane::Demand).unwrap();
        let second = now_claim(&slots, GpuLane::Demand).unwrap();
        assert!(!first.waited() && !second.waited(), "granted as they asked");
        let mut waiter = Box::pin(slots.claim(GpuLane::Demand, Instant::now()));
        assert!((&mut waiter).now_or_never().is_none());
        assert!(!first.recalled(), "a demand claim is never given up");
        drop(first);
        let third = waiter.now_or_never().expect("served").unwrap();
        assert!(third.waited(), "it waited in the queue");
        let secured = {
            let mut sent = third;
            assert!(sent.seal());
            assert!(!sent.recalled());
            sent.secure().expect("its own")
        };
        assert!(secured.waited(), "securing it changes nothing of its wait");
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
        slots.release(0, 0, Some(targets[0].clone()));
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
        /// Every `finish` fails, its slot published again (#531).
        failing_finishes: bool,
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
        /// Nothing: the slots were published before the worker started
        /// ([`SlottedProcessor::published`]).
        Done,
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
                failing_finishes: false,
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

        /// Both slots published now, before any worker: a test claims them
        /// and queues their requests before it runs the loop, whose own
        /// `publish_slots` then does nothing.
        pub(crate) fn published(mut self) -> Self {
            self.republish(0);
            self.republish(1);
            self.publishing = Publishing::Done;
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

        /// Every `finish` returns an error, in time, as a failed submission
        /// or readback does (#531); its slot is published again first.
        pub(crate) fn failing_finishes(mut self) -> Self {
            self.failing_finishes = true;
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

        /// What each slot was last written with.
        pub(crate) fn targets(&self) -> [Arc<VecTarget>; 2] {
            self.targets.clone()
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
            if self.failing_finishes {
                return Err(DdsError::CompressionFailed(
                    "test: the GPU's readback failed".to_string(),
                ));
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
                Publishing::Done => return Ok(()),
            }
            self.republish(0);
            self.republish(1);
            Ok(())
        }
    }
}
