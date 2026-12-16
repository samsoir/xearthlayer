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
//! #421's ordering holds through the claims: a freed slot goes to a demand
//! caller first, and at most one slot is held for prefetch, so a demand tile
//! waits behind one prefetch tile at most, as the worker's `next_begin`
//! rule keeps it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use image::RgbaImage;
use tokio::sync::oneshot;

use super::gpu_channel::GpuLane;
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
    /// Claimed by a caller of this lane, who holds a [`SlotClaim`].
    Claimed(GpuLane),
    /// Taken over by the worker with the tile of a caller of this lane, until
    /// the worker publishes it again.
    TakenOver(GpuLane),
}

impl Slot {
    /// The state's name: `gone`, `free`, `demand` or `prefetch` (the lane
    /// holding it, claimed or taken over).
    fn name(&self) -> &'static str {
        match self {
            Slot::Gone => "gone",
            Slot::Free(_) => "free",
            Slot::Claimed(GpuLane::Demand) | Slot::TakenOver(GpuLane::Demand) => "demand",
            Slot::Claimed(GpuLane::Prefetch) | Slot::TakenOver(GpuLane::Prefetch) => "prefetch",
        }
    }
}

/// A caller waiting for a slot, and when it asked.
type Waiter = (oneshot::Sender<Result<SlotClaim, String>>, Instant);

struct Table {
    slots: Vec<Slot>,
    /// By lane (`GpuLane::index`), oldest first.
    waiting: [VecDeque<Waiter>; 2],
    closed: Option<String>,
}

impl Table {
    /// Whether a caller of `lane` may hold a slot now: demand always,
    /// prefetch only while no slot is held for prefetch.
    fn allows(&self, lane: GpuLane) -> bool {
        lane == GpuLane::Demand
            || !self.slots.iter().any(|s| {
                matches!(
                    s,
                    Slot::Claimed(GpuLane::Prefetch) | Slot::TakenOver(GpuLane::Prefetch)
                )
            })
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
}

/// A GPU unit's upload slots, shared by its worker and its callers.
pub struct UploadSlots {
    table: Mutex<Table>,
}

impl UploadSlots {
    /// `count` slots, none published yet: claims wait for the worker.
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            table: Mutex::new(Table {
                slots: (0..count).map(|_| Slot::Gone).collect(),
                waiting: Default::default(),
                closed: None,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A slot for a tile of `lane`, whose caller asked at `asked_at` (the
    /// start of its wait for the GPU): at once when one is free and the lane
    /// allows it, else after the callers before it.
    ///
    /// Callers are queued at the future's first poll, so "before it" is by
    /// arrival, not by `asked_at`: pass `Instant::now()` as `asked_at`.
    ///
    /// # Errors
    ///
    /// The slots are closed: the GPU failed or its worker stopped.
    pub async fn claim(
        self: &Arc<Self>,
        lane: GpuLane,
        asked_at: Instant,
    ) -> Result<SlotClaim, String> {
        let answer = {
            let mut table = self.lock();
            if let Some(reason) = &table.closed {
                return Err(reason.clone());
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
            let (tx, rx) = oneshot::channel();
            table.waiting[lane.index()].push_back((tx, asked_at));
            rx
        };
        answer
            .await
            .unwrap_or_else(|_| Err("the GPU's upload slots are gone".to_string()))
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
    /// the oldest prefetch caller the lane rule allows. A waiter that left
    /// gives the slot to the next.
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
            let Some((tx, asked_at)) = table.waiting[lane.index()].pop_front() else {
                table.slots[index] = Slot::Free(target);
                return;
            };
            let claim = SlotClaim {
                slots: Arc::clone(self),
                index,
                lane,
                target: Some(target),
                asked_at,
            };
            if let Err(Ok(mut unsent)) = tx.send(Ok(claim)) {
                // The caller left: its slot goes to the next waiter. Taken
                // out of the claim first, so its drop does not lock the table.
                if let Some(target) = unsent.target.take() {
                    table.slots[index] = Slot::Free(target);
                }
            }
        }
    }

    /// The worker's end (#420, #464): every waiter and every later claim is
    /// answered with `reason`, and the free slots are dropped.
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
            for (tx, _) in queue.drain(..) {
                let _ = tx.send(Err(reason.to_string()));
            }
        }
    }

    /// Each slot as `gone`, `free`, `demand` or `prefetch`, for tests.
    #[cfg(test)]
    pub(crate) fn states(&self) -> Vec<&'static str> {
        self.lock().slots.iter().map(Slot::name).collect()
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

    /// The worker takes the slot with its tile: it stays held until the
    /// worker publishes it again, not freed by this claim.
    pub fn take_over(mut self) -> usize {
        self.target = None;
        let mut table = self.slots.lock();
        debug_assert!(
            matches!(table.slots[self.index], Slot::Claimed(_)),
            "upload slot {} taken over while {}",
            self.index,
            table.slots[self.index].name()
        );
        table.slots[self.index] = Slot::TakenOver(self.lane);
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
        assert_eq!(slots.states(), vec!["demand", "free"]);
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

    /// Catches: two slots held for prefetch, which would make a demand tile
    /// wait behind two prefetch tiles (#421).
    #[test]
    fn at_most_one_slot_is_held_for_prefetch() {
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
            "still one held for prefetch"
        );
        drop(first);
        assert_eq!(
            second.now_or_never().unwrap().unwrap().lane(),
            GpuLane::Prefetch
        );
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
            "GPU device lost: test"
        );
        assert_eq!(
            waiting.now_or_never().unwrap().unwrap_err(),
            "GPU device lost: test"
        );
        let later = slots
            .claim(GpuLane::Prefetch, Instant::now())
            .now_or_never()
            .unwrap();
        assert_eq!(later.unwrap_err(), "GPU device lost: test");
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
        assert_eq!(later.unwrap_err(), "stopped");
    }

    #[test]
    fn a_slot_published_after_the_close_stays_gone() {
        let slots = UploadSlots::new(1);
        slots.close("stopped");
        slots.publish(0, Arc::new(VecTarget::default()));
        assert_eq!(slots.states(), vec!["gone"]);
    }

    #[test]
    fn a_taken_over_prefetch_slot_counts_as_held_for_prefetch() {
        let (slots, _) = two_free();
        let _index = now_claim(&slots, GpuLane::Prefetch).unwrap().take_over();
        assert_eq!(slots.states(), vec!["prefetch", "free"]);
        let mut second = Box::pin(slots.claim(GpuLane::Prefetch, Instant::now()));
        assert!((&mut second).now_or_never().is_none());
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

    /// Depth two, a slot per tile in flight: records how each tile's level
    /// 0 arrived, publishes a slot again when its tile is finished or
    /// abandoned, and leaves the payload zeros.
    pub(crate) struct SlottedProcessor {
        slots: Arc<UploadSlots>,
        targets: [Arc<VecTarget>; 2],
        seen: Arc<Mutex<Vec<Level0>>>,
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
            _image: &RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _payload_len: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
        ) -> Result<Option<usize>, DdsError> {
            self.pass_gate();
            self.seen.lock().unwrap().push(Level0::Worker);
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
            Ok(Some(index))
        }

        fn finish(
            &mut self,
            tile: Option<usize>,
            _image: RgbaImage,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
            _payload: &mut [u8],
        ) -> Result<(), DdsError> {
            if let Some(f) = &self.on_finish {
                f();
            }
            if let Some(index) = tile {
                self.republish(index);
            }
            Ok(())
        }

        fn abandon(&mut self, tile: Option<usize>) {
            assert!(!self.abandon_panics, "test: abandon panicked");
            if let Some(index) = tile {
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
