//! GPU encoder channel for mpsc-based GPU compression.
//!
//! Provides the message types and channel handle for submitting
//! full tile requests to a dedicated GPU worker thread. The worker
//! owns the mip chain, reducing cross-thread round-trips: since #424 it
//! uploads level 0 only, and the GPU builds the chain (`dds::gpu_mips`),
//! compresses every level and copies the blocks out in one submission
//! per tile ([`WgpuTileProcessor`]).
//!
//! The worker is split in two (#419): the loop (`try_spawn_unit_worker`:
//! receive, shutdown, `catch_unwind`, drain, reply, the loop's own timing)
//! is generic over a [`PipelinedProcessor`], which begins and finishes
//! each tile's work (a [`TileProcessor`] does a tile in one call). The
//! production processor is [`WgpuTileProcessor`]; tests drive the real loop
//! with processors that panic, fail, wait on a gate or record order, so the
//! loop is covered without a GPU. The loop reads the time on a [`Clock`]:
//! tests give it one that moves only when a fake processor advances it, and
//! the rules it applies ([`HangRule`], the miss count, what becomes of the
//! processor) are tested with plain values.
//!
//! # When the GPU fails (#420)
//!
//! The worker publishes its health ([`SharedGpuHealth`]) and gives back every
//! image the GPU did not consume, as [`GpuEncodeReply::Returned`];
//! [`GpuEncoderChannel::send_tile`] then ends the tile as the CPU's
//! ([`TileEnd::Cpu`]) and `DdsEncoder` encodes the image with its CPU
//! compressor (ISPC). The health turns Failed, for the rest of the session, on a panic the loop
//! catches, on a lost device (the callback `create_gpu_device` registers)
//! and on [`MISSES_BEFORE_FAILED`] tiles in a row that missed: past their
//! [`TILE_DEADLINE`], or failed in time, as every tile does on a destroyed
//! device ([`HangRule`]). Then the worker hands its whole queue back, both
//! lanes' (close both channels, answer every request in them) and ends, and
//! the channels hand every later image back without sending it. A tile past
//! its deadline on a GPU not yet failed hands back only the demand requests
//! queued behind it. A demand request the worker takes after it waited
//! longer than the deadline in the queue, from its caller's send, is handed
//! back too ([`HangRule::waited_out`]); that is not a miss and never fails
//! the GPU. So no demand caller waits much longer than the deadline plus one
//! tile: the tile that was in progress when its wait passed the deadline, or
//! its own. Prefetch callers have no deadline (see below). A tile the GPU
//! took and failed, in time or late, a panic in its processor call
//! included, has lost its image: it ends [`TileEnd::Rebuild`], and its
//! caller builds it again on the CPU from the chunks it kept (#531). A tile
//! begun behind the one that failed the GPU or panicked is handed back with
//! its image (#425).
//!
//! All of that needs the worker to come back from the processor. A GPU
//! stuck in a driver call never does (#529): the stuck rule
//! (`dds::compute::STUCK_AFTER`, `ScheduledGpu::fail_if_stuck`) is applied
//! from outside the worker, by every decision, the dashboard's tick and
//! the unit's watch thread ([`WATCH_THREAD`], every [`WATCH_EVERY`]), and
//! fails the GPU as stuck once its oldest tile in flight has run 6 s. Every
//! caller still waiting for that worker then leaves: one whose request is
//! in the channel or in flight ends [`TileEnd::Rebuild`] (its image is the
//! worker's), one waiting for an upload slot is refused and keeps its
//! image ([`TileEnd::Cpu`]), a prefetch tile waiting its turn to be
//! assembled takes the chunk-row build. A worker that comes back after
//! that answers nobody, ends `LoopEnd::Stuck` (or `LoopEnd::Missed { hung:
//! true }`, when the late tile is the third miss in a row) and leaves the
//! device undropped, as it does whenever the GPU is stuck. Demand tiles do
//! not wait for the 6 s: one the worker has not begun leaves for the CPU
//! once its own wait is past the deadline behind a tile in flight past it
//! ([`HangRule::behind_a_late_tile`]), which fails nothing.
//!
//! # One operation for a tile (#475, #486)
//!
//! A tile routed to a GPU goes through [`GpuEncoderChannel::send_tile`]
//! on its lane's channel: it claims an upload slot, writes level 0 into it
//! on its caller's blocking thread ([`BlockingWork`]), seals the slot,
//! sends the request and awaits the worker, and starts again from the
//! claim when the tile yields its slot to demand. A prefetch tile has one
//! step before it is assembled, the wait for its turn
//! ([`GpuEncoderChannel::wait_to_assemble`], "Prefetch tiles assembled
//! ahead" below), which is the operation's first step for it: the tile's
//! place in the queue depth is taken there and handed to `send_tile` with
//! the tile ([`TileForGpu::in_depth`]). The operation owns what the tile
//! is counted as: its place in the queue depth from its first wait on its
//! GPU (a prefetch tile's wait for its turn, a demand tile's first ask for
//! a slot) to its end, the cancel rule (`is_the_cpus`), and the lane's
//! counters, each through the one helper that counts it. Its end is a
//! [`TileEnd`], or an [`AssemblyTurn`] for a tile that ended before it was
//! assembled, which the caller maps (the routing record is
//! [`TileEnd::outcome`]) and never second-guesses: a tile the CPU is to
//! encode comes back with its image, and is encoded.
//!
//! # Two lanes, one GPU (#421)
//!
//! The demand lane (FUSE) and the prefetch lane each send on a channel of
//! their own ([`GpuLane`], [`gpu_lanes`]), built apart so nothing on the
//! demand side can name the prefetch channel and no priority travels with a
//! request. The worker reads both ([`WorkerQueues`]): whenever it is free it
//! takes a demand request, and a prefetch request only while the demand
//! channel is empty and no demand tile is on its way to it (see "A prefetch
//! tile written ahead" below). The tile in progress is never preempted, so
//! the most a prefetch tile can delay a demand tile is one prefetch tile on
//! the GPU: that one tile is the residual of the no-harm contract in GPU
//! mode. Prefetch may starve under sustained demand; that is the intended
//! trade.
//!
//! The deadline machinery that exists for the FUSE timeout applies to the
//! demand channel only: a demand request that waited past the deadline is
//! handed back ([`HangRule::waited_out`]), and a late tile hands back the
//! demand requests queued behind it. Prefetch has no deadline: a prefetch
//! request waits for the GPU however long demand keeps it busy. When the GPU
//! fails or the worker shuts down, both channels are closed and every
//! request in either is answered.
//!
//! No policy decides what a full channel does: a unit's channels hold one
//! request per upload slot, and a request is sent holding its slot, so its
//! place in the channel is its slot's (the one prefetch request whose slot
//! went to a demand tile keeps its place until the worker takes it, and no
//! prefetch slot is claimed meanwhile). What a caller waits for is the slot
//! (`gpu_upload`): demand first, the queue-age valve applied when its turn
//! comes. A full channel on that path is a broken invariant, answered by
//! handing the tile back for the CPU with a warning, never by a wait. Only
//! a request without a slot (a processor that writes level 0 itself, which
//! only the tests' processors do) waits for room in its channel.
//!
//! # Two tiles in flight (#425)
//!
//! [`WgpuTileProcessor`] has two resource sets, so the worker can begin a
//! tile (submit its work) while the GPU still runs the one before, and
//! only then wait for that one, copy it out and answer it. `next_begin`
//! decides: only a request already queued is begun ahead (a finished tile
//! is never held back for one that has not arrived), demand first, and
//! never a second prefetch tile, so a demand request still waits behind
//! one prefetch tile at most. Tiles are finished, judged and answered in
//! the order they were taken; each has its own deadline, from when it
//! became the oldest tile in flight (`judged_from`): when the worker took
//! it, or when the tile ahead of it finished. A late tile hands back a
//! demand tile begun behind it, as it hands back the demand queue, and a
//! shutdown finishes every tile begun before it fails the queue.
//!
//! # A prefetch tile written ahead, on loan to demand (#486)
//!
//! With upload slots, prefetch tiles never overlap on the GPU, but the
//! next one is written into the second slot while the one before is in
//! flight, and the worker begins it the moment that one finishes: the GPU
//! does not idle through a 64 MiB write between prefetch tiles. Demand
//! must see none of it. Three rules, the first two the slots'
//! (`gpu_upload`), which publish what the worker needs
//! (`UploadSlots::lanes`):
//!
//! - **Prefetch waits for demand.** While the unit has a demand tile at
//!   all (one whose caller waits for a slot, one whose slot is written or
//!   sent, or one in flight) prefetch claims no slot. Nothing is written
//!   ahead while demand tiles arrive, and a demand tile that comes a
//!   moment after another finds the free slot free.
//! - **The written slot is on loan.** A demand caller that finds no free
//!   slot gets the slot of the prefetch tile written ahead: at once when
//!   that tile is written and sent; before its write if that has not
//!   started; at the end of its write otherwise. So it writes while the
//!   prefetch tile in flight is still on the GPU. The prefetch tile
//!   yields: its request, if it was sent, is void, the worker takes it as
//!   soon as it is between tiles and answers [`GpuEncodeReply::Yielded`],
//!   and it claims a slot again, which waits for demand by the first
//!   rule. A yielded tile is not encoded on the CPU and is no failure: it
//!   is counted `yielded`. The request of a prefetch caller that left
//!   (its job cancelled, its future dropped) is void the same way: its
//!   slot is free at once, and the worker takes the request to drop it,
//!   whatever it holds back.
//! - **The hold.** While a demand tile is coming the worker begins no
//!   prefetch tile ([`next_take`] answers [`NextTake::Hold`], `next_begin`
//!   nothing): it finishes what it has begun and then blocks, woken by the
//!   demand request or by a change in what the slots say (the demand tile
//!   no longer coming: its claim dropped, its caller cancelled, the slots
//!   closed; or the held request void). A held request stays in its
//!   channel, so a shutdown, a failed GPU and the drain answer it as any
//!   queued request.
//!
//! The prefetch tile in flight is never touched, and a slot the worker has
//! secured for a tile it is about to begin is no longer on loan. So a
//! demand tile waits behind one prefetch tile at most, and through a run
//! of demand tiles both slots are demand's: each tile is written while the
//! one before is on the GPU.
//!
//! # Prefetch tiles assembled ahead (#532)
//!
//! A prefetch tile waits for demand, however long, and a tile assembled
//! holds a 64 MiB canvas while it does. So a prefetch tile waits its turn
//! before it is assembled ([`GpuEncoderChannel::wait_to_assemble`]): at
//! most `PREFETCH_ASSEMBLY_AHEAD` prefetch tiles of a unit are being
//! assembled or hold a canvas the worker has not begun, and the others
//! hold their chunks only. The place is kept in the tile's [`Reservation`],
//! so it goes back when the worker has the tile in flight or the tile
//! ends otherwise, and a yielded tile, which has its canvas back, keeps
//! it. Demand takes no place and waits for none. A tile waiting its turn
//! is in its lane's queue depth, as one waiting for a slot is: the wait is
//! where the lane's backlog stands.

mod inner {
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::future::BoxFuture;
    use tracing::Instrument;

    use image::RgbaImage;
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio_util::sync::CancellationToken;

    use crate::dds::calibration::{kernel_name, median, KernelRun, StartTrial, TrialReport};
    use crate::dds::compute::{GpuUnitLoad, Outcome, Reservation, ScheduledGpu, STUCK_AFTER};
    use crate::dds::gpu_bc1::{Bc1Encoder, Bc1Kernel};
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::dds::gpu_mips::{
        chain_bytes, chain_plan, gpu_filter, upload_row_bytes, write_level0, LevelPlan, MipChain,
        MipPipeline,
    };
    use crate::dds::gpu_stats::{DepthGuard, GpuEncodeStats};
    use crate::dds::gpu_timestamps::{KernelTimer, TimerError};
    use crate::dds::gpu_upload::{
        ClaimRefused, LaneState, SentSlot, SlotClaim, UploadSlots, Yielded,
    };
    pub use crate::dds::lane::GpuLane;
    use crate::dds::layout;
    use crate::dds::{DdsError, DdsFormat};

    /// What a channel holds when its requests carry no upload slot: the
    /// worker writes level 0 itself (a processor without upload slots, which
    /// only the tests' processors are) and the channel is all that bounds
    /// the tiles waiting for it. A GPU unit's channels hold one request per
    /// upload slot instead ([`start_gpu_unit`]).
    pub const CHANNEL_CAPACITY: usize = 32;

    /// The reason a tile carries when it held an upload slot and found its
    /// channel full all the same. Never, by construction: a unit's channels
    /// hold one request per slot.
    pub const CHANNEL_FULL: &str = "the GPU's channel was full";

    /// What one of the worker's channels holds when it looks (#421).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum QueueState {
        /// At least one request is buffered.
        Ready,
        /// Nothing buffered, and a sender may still send.
        Empty,
        /// Nothing buffered, and every sender is gone.
        Closed,
    }

    /// What the worker does next, by [`next_take`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum NextTake {
        /// Take the next request of this lane.
        Take(GpuLane),
        /// A prefetch request is queued and a demand tile is coming: take
        /// nothing, and wait for the demand request or for the demand tile
        /// to stop coming.
        Hold,
        /// Wait for a request.
        Wait,
        /// Both lanes are closed and empty: the loop ends.
        End,
    }

    /// The lane rule (#421): a demand request whenever one is buffered, a
    /// prefetch request only while the demand channel holds none and no
    /// demand tile is coming, and the end once both channels are closed and
    /// empty.
    ///
    /// `demand_coming`: a demand caller waits for an upload slot, or holds
    /// one the worker has not begun (`LaneState::demand_coming`, #486).
    /// The prefetch request is then held for it, so a prefetch tile written
    /// ahead never gets between a demand tile and the GPU. Not once the
    /// demand channel is closed: nothing can come through it.
    pub(super) fn next_take(
        demand: QueueState,
        prefetch: QueueState,
        demand_coming: bool,
    ) -> NextTake {
        match (demand, prefetch) {
            (QueueState::Ready, _) => NextTake::Take(GpuLane::Demand),
            (QueueState::Empty, QueueState::Ready) if demand_coming => NextTake::Hold,
            (_, QueueState::Ready) => NextTake::Take(GpuLane::Prefetch),
            (QueueState::Closed, QueueState::Closed) => NextTake::End,
            _ => NextTake::Wait,
        }
    }

    /// What the worker does with a request it took, by [`admit`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Admission {
        /// Its job was cancelled before the tile started: answer
        /// [`GpuEncodeReply::Cancelled`], encode nothing (#422).
        Skip,
        /// It waited past the deadline on a lane that has one: hand its
        /// image back for the CPU (#420, #421).
        HandBack,
        /// Its caller left on a cancel: nobody is waiting, drop it (#422).
        CallerLeft,
        /// Encode it: the worker has claimed it ([`RequestClaim::start`]).
        Start,
    }

    /// The worker's decision on a request taken from `lane` after waiting
    /// `queue_wait`, whose job is `job_cancelled`, under `rule`. A request
    /// still queued in `claim` is claimed for the worker when the answer is
    /// [`Admission::Start`]; none of the others is a miss.
    pub(super) fn admit(
        lane: GpuLane,
        job_cancelled: bool,
        queue_wait: Duration,
        rule: &HangRule,
        claim: &RequestClaim,
    ) -> Admission {
        if job_cancelled {
            Admission::Skip
        } else if lane.has_deadline() && rule.waited_out(queue_wait) {
            Admission::HandBack
        } else if claim.start() {
            Admission::Start
        } else {
            Admission::CallerLeft
        }
    }

    /// The worker's two inputs (#421): it takes from `demand` whenever it is
    /// free, and from `prefetch` only while `demand` is empty and no demand
    /// tile is coming ([`next_take`]).
    pub struct WorkerQueues {
        /// The demand lane's requests.
        pub demand: mpsc::Receiver<GpuEncodeRequest>,
        /// The prefetch lane's requests.
        pub prefetch: mpsc::Receiver<GpuEncodeRequest>,
    }

    /// What [`WorkerQueues::take`] found.
    // Returned and matched at once, one at a time: a boxed request would
    // be an allocation a tile to save bytes nothing keeps.
    #[allow(clippy::large_enum_variant)]
    enum Taken {
        Request(GpuLane, GpuEncodeRequest),
        /// Nothing to take now, and at least one channel still open:
        /// nothing is queued, or only a prefetch request held for a demand
        /// tile that is coming.
        Empty,
        /// Both channels closed and empty: every sender is gone.
        Closed,
    }

    impl WorkerQueues {
        /// The demand and prefetch receivers.
        pub fn new(
            demand: mpsc::Receiver<GpuEncodeRequest>,
            prefetch: mpsc::Receiver<GpuEncodeRequest>,
        ) -> Self {
            Self { demand, prefetch }
        }

        /// The next request by the lane rule ([`next_take`]).
        fn take(&mut self, demand_coming: bool) -> Taken {
            match next_take(state(&self.demand), state(&self.prefetch), demand_coming) {
                NextTake::Take(lane) => match self.lane(lane).try_recv() {
                    Ok(request) => Taken::Request(lane, request),
                    // The one reader: a buffered request is still there.
                    Err(_) => Taken::Empty,
                },
                NextTake::Hold | NextTake::Wait => Taken::Empty,
                NextTake::End => Taken::Closed,
            }
        }

        fn lane(&mut self, lane: GpuLane) -> &mut mpsc::Receiver<GpuEncodeRequest> {
            match lane {
                GpuLane::Demand => &mut self.demand,
                GpuLane::Prefetch => &mut self.prefetch,
            }
        }

        /// Closes both channels and gives every request in either to
        /// `answer`, until no sender of either holds a slot (#464): both are
        /// closed first, so no later send on either succeeds, then each is
        /// read to its end. Returns how many requests were answered.
        ///
        /// Must be called off any runtime, on the worker's own thread.
        pub(super) fn drain(&mut self, mut answer: impl FnMut(GpuEncodeRequest)) -> usize {
            self.demand.close();
            self.prefetch.close();
            drain(&mut self.demand, &mut answer) + drain(&mut self.prefetch, &mut answer)
        }
    }

    /// What `rx` holds now, without taking anything from it.
    fn state(rx: &mpsc::Receiver<GpuEncodeRequest>) -> QueueState {
        if !rx.is_empty() {
            QueueState::Ready
        } else if rx.is_closed() {
            QueueState::Closed
        } else {
            QueueState::Empty
        }
    }

    /// Not test-only: the loop's system test
    /// (`tests/gpu_hand_back_order.rs`) builds its worker this way, and it
    /// cannot see `#[cfg(test)]` items. Production builds both lanes
    /// ([`gpu_lanes`]).
    impl From<mpsc::Receiver<GpuEncodeRequest>> for WorkerQueues {
        /// One demand channel and no prefetch: the prefetch queue is closed
        /// from the start. For tests of the loop that need one lane only.
        fn from(demand: mpsc::Receiver<GpuEncodeRequest>) -> Self {
            let (_, prefetch) = mpsc::channel(1);
            Self { demand, prefetch }
        }
    }

    /// The two lanes' channel handles (#421), each with its own sender and
    /// stats, sharing the worker's health and shutdown token.
    pub struct GpuEncoderChannels {
        /// What the demand lane's encoder sends on.
        pub demand: GpuEncoderChannel,
        /// What the prefetch lane's encoder sends on.
        pub prefetch: GpuEncoderChannel,
    }

    /// Two channels for one worker (#421), the demand channel holding
    /// `demand_capacity` requests and the prefetch channel
    /// `prefetch_capacity` (each at least one). A GPU unit gives both its
    /// upload slot count ([`start_gpu_unit`]): a request holds a slot, so
    /// no more can be queued. Returns the handles and the worker's side.
    pub fn gpu_lanes(
        demand_capacity: usize,
        prefetch_capacity: usize,
        health: SharedGpuHealth,
        shutdown: CancellationToken,
    ) -> (GpuEncoderChannels, WorkerQueues) {
        let (demand_tx, demand_rx) = mpsc::channel(demand_capacity.max(1));
        let (prefetch_tx, prefetch_rx) = mpsc::channel(prefetch_capacity.max(1));
        let channels = GpuEncoderChannels {
            demand: GpuEncoderChannel::new(demand_tx, health.clone(), shutdown.clone()),
            prefetch: GpuEncoderChannel::new(prefetch_tx, health, shutdown)
                .on_lane(GpuLane::Prefetch),
        };
        (channels, WorkerQueues::new(demand_rx, prefetch_rx))
    }

    /// What each of a unit's channels holds (#486): one request per upload
    /// slot, `slot_count` (a request is sent holding its slot, so a send
    /// never finds its channel full), or [`CHANNEL_CAPACITY`] for a
    /// processor without slots, whose senders wait on the channel.
    pub(super) fn channel_capacity(slot_count: Option<usize>) -> usize {
        slot_count.unwrap_or(CHANNEL_CAPACITY)
    }

    /// The failure every request still queued at shutdown is answered with.
    const SHUT_DOWN: &str = "GPU worker shut down";

    /// The GPU's failure when its worker refuses a send while it is not
    /// shut down.
    const WORKER_STOPPED: &str = "GPU worker stopped unexpectedly";

    /// The worker thread's name, in `top` and profilers (#423).
    pub const WORKER_THREAD: &str = "xel-gpu-encoder";

    /// The GPU's time for one tile, from the worker taking it, or, for a
    /// tile begun behind another, from that one's finish (#425): the tile's
    /// poll waits for what remains of it (#420). A 4096 tile takes tens of
    /// milliseconds on a working GPU; the FUSE generation timeout is 10 s.
    pub const TILE_DEADLINE: Duration = Duration::from_secs(2);

    /// Tiles in a row past [`TILE_DEADLINE`], or failed, that fail the GPU
    /// (#420).
    pub const MISSES_BEFORE_FAILED: u32 = 3;

    // The stuck rule's threshold is the time three misses in a row take
    // (`dds::compute::STUCK_AFTER`, #529): a GPU stuck in one call is
    // failed when one making progress, late on every tile, would be.
    const _: () =
        assert!(STUCK_AFTER.as_nanos() == TILE_DEADLINE.as_nanos() * MISSES_BEFORE_FAILED as u128);

    /// The watch thread's name (#529): one per GPU unit.
    pub const WATCH_THREAD: &str = "xel-gpu-watch";

    /// How often a GPU unit's watch thread applies the stuck rule (#529),
    /// tiles or not: a GPU stuck in a driver call is found at most this
    /// long after its tile ran past `STUCK_AFTER`, so its callers are on
    /// the CPU by 6.25 s.
    pub const WATCH_EVERY: Duration = Duration::from_millis(250);

    /// When the worker gives up on a GPU that stops making progress or
    /// fails every tile: a tile that takes [`deadline`](Self::deadline) or
    /// longer is a miss, and so is one that fails in time (a destroyed
    /// device refuses every submission at once, with no panic and no hang);
    /// [`misses`](Self::misses) in a row fail the GPU. A tile that succeeds
    /// in time resets the count. The default is [`TILE_DEADLINE`] and
    /// [`MISSES_BEFORE_FAILED`]. Both times are read on the worker's
    /// [`Clock`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct HangRule {
        /// The time one tile may take, from the worker taking it, or, for a
        /// tile begun behind another, from that one's finish (#425).
        pub deadline: Duration,
        /// Missed tiles in a row that fail the GPU.
        pub misses: u32,
    }

    impl HangRule {
        /// Whether a request that waited `queue_wait` in the queue, from its
        /// caller starting the send, is handed back unprocessed when the
        /// worker takes it: past the [`deadline`](Self::deadline). Such a
        /// request is not a miss and does not fail the GPU; it bounds every
        /// demand caller's wait to about the deadline plus one tile, however
        /// deep the queue. The worker applies it to the demand channel only:
        /// it exists for the FUSE timeout, and a prefetch request has no
        /// deadline (#421). The one place this threshold is decided.
        pub fn waited_out(&self, queue_wait: Duration) -> bool {
            queue_wait > self.deadline
        }

        /// The caller's side of the queue-age valve (#529): whether a demand
        /// tile its GPU has not begun, queued or waiting for an upload slot,
        /// that has waited `waited` from its first ask leaves for the CPU,
        /// its GPU's oldest tile in flight having run `oldest_ran` (`None`:
        /// nothing in flight): when it has waited out the deadline
        /// ([`waited_out`](Self::waited_out)) behind a tile that is late
        /// ([`is_late`](Self::is_late)). The worker's own valve
        /// ([`waited_out`](Self::waited_out)) is applied only when it takes
        /// the request, which a GPU stuck in one call never does, and a
        /// GPU stuck in one call is failed only at `STUCK_AFTER`: this
        /// sends the tiles X-Plane waits for to the CPU at the deadline. It
        /// fails nothing, and only a tile behind a late one leaves: a tile
        /// that merely queued behind tiles in time is the worker's to judge.
        /// The one place this is decided.
        pub fn behind_a_late_tile(&self, waited: Duration, oldest_ran: Option<Duration>) -> bool {
            self.waited_out(waited) && oldest_ran.is_some_and(|ran| self.is_late(ran))
        }

        /// Whether a tile that took `took`, from the instant it is judged
        /// from (`judged_from`: its taking, or the finish of the tile ahead
        /// of it), missed the [`deadline`](Self::deadline): at it or past
        /// it. The one place this threshold is decided.
        pub fn is_late(&self, took: Duration) -> bool {
            took >= self.deadline
        }
    }

    /// The instant a tile's time on the GPU is judged from, and its
    /// deadline runs from (#420, #425): when it became the oldest tile in
    /// flight. That is when the worker took it, or, for a tile begun behind
    /// another, when the tile ahead of it finished, whichever is later. So a
    /// tile is never charged for the one ahead of it: one late tile is one
    /// miss, and a backlog of tiles each in time is in time, as when the
    /// worker ran one tile at a time. `ahead_finished` is when the worker
    /// last finished a tile, `None` before its first. The one place this is
    /// decided.
    pub(super) fn judged_from(taken: Instant, ahead_finished: Option<Instant>) -> Instant {
        ahead_finished.map_or(taken, |finished| finished.max(taken))
    }

    impl Default for HangRule {
        fn default() -> Self {
            Self {
                deadline: TILE_DEADLINE,
                misses: MISSES_BEFORE_FAILED,
            }
        }
    }

    /// Where the worker loop and [`GpuEncoderChannel`] read the time that
    /// [`HangRule`] judges: a request's `sent_at`, when the worker takes it,
    /// and when the processor returns. The channel and its worker must share
    /// one clock.
    ///
    /// Production uses [`SystemClock`], the default of [`UnitSpec::new`]
    /// and [`GpuEncoderChannel::new`]. Tests give both a clock they
    /// advance themselves ([`spawn_tile_worker_with_clock`],
    /// [`GpuEncoderChannel::with_clock`]), so a tile is late, or a request
    /// waited out, because the test said so and never because the machine
    /// was slow.
    pub trait Clock: Send + Sync {
        /// The current instant on this clock.
        fn now(&self) -> Instant;
    }

    /// The clock the worker and the channel share.
    pub type SharedClock = Arc<dyn Clock>;

    /// The real clock: [`Instant::now`].
    #[derive(Clone, Copy, Debug, Default)]
    pub struct SystemClock;

    impl Clock for SystemClock {
        fn now(&self) -> Instant {
            Instant::now()
        }
    }

    /// Wall time of each stage of one tile on the GPU path.
    ///
    /// The worker loop fills [`queue_wait`](Self::queue_wait),
    /// [`process`](Self::process) and [`overlapped`](Self::overlapped); the
    /// processor fills the stages inside its calls. Since #424 the whole
    /// tile is one submission: level 0 is uploaded, and the GPU builds the
    /// mip chain, compresses every level and copies the blocks out. The
    /// [`gpu`](Self::gpu) figure is wall time from recording that
    /// submission to the end of its poll, so it includes the driver and the
    /// synchronisation; [`gpu_mips`](Self::gpu_mips) and
    /// [`gpu_kernel`](Self::gpu_kernel) are the GPU's own time for its
    /// compute passes, from timestamp queries, where the device has them
    /// (#476).
    ///
    /// With two tiles in flight (#425) the stages of one tile overlap the
    /// next's. [`upload`](Self::upload), [`gpu_mips`](Self::gpu_mips),
    /// [`gpu_kernel`](Self::gpu_kernel) and [`readback`](Self::readback)
    /// are still this tile's own cost. [`gpu`](Self::gpu) and
    /// [`process`](Self::process) are not: they are wall time that includes
    /// other tiles' work, so under a backlog they are latency, not cost per
    /// tile, and the throughput is tiles over wall time.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct GpuTileTiming {
        /// From the caller's start to the worker taking the request: with an
        /// upload slot (#486), from its claim, so the wait for a slot and
        /// the caller's write of level 0 are in it; without one, from the
        /// start of its send, the wait for room in the channel included,
        /// and for a lone tile the idle worker's wake-up alone: it blocks
        /// on its channels rather than poll them (#423).
        pub queue_wait: Duration,
        /// The CPU's part of the upload: creating the tile's GPU resources,
        /// on the first tile of a size only (they are kept for the next,
        /// #423), and writing level 0 into the persistently mapped upload
        /// buffer, the image's one copy on the CPU (#424). The copy into
        /// the level 0 texture runs on the GPU, inside [`gpu`](Self::gpu).
        pub upload: Duration,
        /// Recording the tile's one submission, the submit, and the blocking
        /// poll until the GPU has run it: the copy of level 0 into its
        /// texture, the mip chain, the BC1 kernel and the copy of the blocks
        /// into the readback buffer, with the driver and the waiting. Its
        /// poll starts only when the tile's turn to finish comes: for a tile
        /// begun behind another (#425), the GPU runs part or all of its
        /// work while the worker finishes that one and begins the next, and
        /// that part is in no stage of this tile. Under overlap `gpu` is
        /// what the worker still waited for, not the tile's GPU time, and
        /// is often less than [`gpu_mips`](Self::gpu_mips) +
        /// [`gpu_kernel`](Self::gpu_kernel).
        pub gpu: Duration,
        /// The mip shader's own time on the GPU, every level below level 0
        /// in one compute pass, from its timestamps (#424): this tile's
        /// cost, whatever else was in flight. Within [`gpu`](Self::gpu)
        /// for a tile with nothing in flight beside it; under overlap
        /// (#425) part of it can run before the tile's poll starts, so
        /// `gpu_mips` + [`gpu_kernel`](Self::gpu_kernel) above `gpu` is
        /// normal. `None` for a tile of one level, which builds no level,
        /// and when [`gpu_kernel`](Self::gpu_kernel) is `None`.
        pub gpu_mips: Option<Duration>,
        /// The BC1 kernel's own time on the GPU, every level in one compute
        /// pass: its end timestamp less its begin (#476): this tile's cost,
        /// whatever else was in flight. For a tile with nothing in flight
        /// beside it, within [`gpu`](Self::gpu), which adds the copies, the
        /// mip chain, the driver and the synchronisation; under overlap
        /// (#425) see [`gpu_mips`](Self::gpu_mips). `None` when the device
        /// has no timestamp queries (`wgpu::Features::TIMESTAMP_QUERY`) or
        /// the tile's timestamps could not be read.
        pub gpu_kernel: Option<Duration>,
        /// Checking the readback's map, and copying the mapped blocks into
        /// the DDS file: the payload's one copy (#423), one copy of the
        /// whole chain since #424.
        pub readback: Duration,
        /// From the worker taking the tile to its finish returning, as the
        /// loop timed it: the tile's latency in the worker, not its cost.
        /// For a tile begun while another was in flight (#425) it includes
        /// finishing and answering that one, and, when the next tile is
        /// begun before this one is finished, beginning that one too, so
        /// under a steady backlog it is about two tile periods. The tile is
        /// judged against the deadline by its own time only, from when it
        /// became the oldest tile in flight (#420, #425).
        pub process: Duration,
        /// Whether the worker began this tile while another tile was in
        /// flight (#425): counted per sample as `overlapped`, to show the
        /// overlap happens.
        pub overlapped: bool,
    }

    /// Message sent from callers to the GPU worker for compression.
    pub struct GpuEncodeRequest {
        /// Source RGBA image (moved, not cloned).
        pub image: RgbaImage,
        /// The target block compression format.
        pub format: DdsFormat,
        /// Number of mipmap levels to generate (including original).
        pub mipmap_count: usize,
        /// When the caller started to send: the start of the queue wait, on
        /// the worker's [`Clock`].
        pub sent_at: Instant,
        /// The DDS file the tile is written into (#423): allocated once by
        /// the encoder at its exact size, the header written; the worker
        /// writes the chain after [`layout::HEADER_LEN`] in place and sends
        /// the same buffer back.
        pub output: Vec<u8>,
        /// The job's cancellation token (#422): the worker skips a request
        /// whose job is cancelled before it starts the tile, answering
        /// [`GpuEncodeReply::Cancelled`].
        pub cancel: CancellationToken,
        /// Whether the worker started the tile or its caller left (#422).
        pub claim: RequestClaim,
        /// The tile's place in its GPU unit's count of tiles routed and not
        /// yet taken (#475): dropped once the worker has the tile in flight,
        /// or before its caller is answered on any other path. `None` outside
        /// the scheduler. After its caller abandons a sent request the place
        /// still counts as waiting until the worker pops it: the tile is
        /// still routed and not yet taken. Declared before `response`, so a
        /// request dropped whole releases its place before its caller wakes
        /// with `Dropped`.
        pub reservation: Option<Reservation>,
        /// The upload slot its caller wrote level 0 into (#486), sealed:
        /// secured and taken over by the worker when the tile begins, freed
        /// otherwise. A prefetch request's may be void by then (its slot
        /// went to a demand tile, or its caller left): the tile is not
        /// begun. `None`: the worker writes level 0. Declared after
        /// `reservation` and before `response`, so a request dropped whole
        /// frees its slot before its caller wakes with `Dropped`.
        pub slot: Option<SlotClaim>,
        /// One-shot channel for returning the compressed data (or error).
        pub response: oneshot::Sender<GpuEncodeReply>,
    }

    impl GpuEncodeRequest {
        /// A request for `image`, written into the DDS file `output`, sent at
        /// `sent_at` on the worker's [`Clock`], for a job whose token is
        /// `cancel`, and the receiver of its reply.
        pub fn new(
            image: RgbaImage,
            format: DdsFormat,
            mipmap_count: usize,
            output: Vec<u8>,
            sent_at: Instant,
            cancel: CancellationToken,
        ) -> (Self, oneshot::Receiver<GpuEncodeReply>) {
            let (response, reply) = oneshot::channel();
            let request = Self {
                image,
                format,
                mipmap_count,
                sent_at,
                output,
                cancel,
                claim: RequestClaim::default(),
                reservation: None,
                slot: None,
                response,
            };
            (request, reply)
        }

        /// Tests only: the same request, counted in its unit's waiting
        /// tiles until the worker takes it (#475). The channel sets the
        /// place itself (`encode_chain`).
        #[cfg(test)]
        pub(super) fn with_reservation(mut self, reservation: Reservation) -> Self {
            self.reservation = Some(reservation);
            self
        }

        /// Gives up the request's places (#475): it stops counting as
        /// waiting before its caller hears of it.
        fn release_places(&mut self) {
            self.reservation = None;
            self.slot = None;
        }

        /// Tests only: answers the request as the worker does, its places
        /// released before its caller hears; `reply` is given the
        /// request's image and file.
        #[cfg(test)]
        pub(crate) fn answer_as_worker(
            mut self,
            reply: impl FnOnce(RgbaImage, Vec<u8>) -> GpuEncodeReply,
        ) {
            self.release_places();
            let _ = self.response.send(reply(self.image, self.output));
        }
    }

    /// What a scheduled tile carries to its GPU besides its image (#475).
    #[derive(Default)]
    pub(super) struct RequestExtras {
        /// Its place in the unit's waiting tiles.
        pub reservation: Option<Reservation>,
        /// The slot level 0 was written into (#486).
        pub slot: Option<SlotClaim>,
    }

    /// Who has a queued request (#422): the worker, once it starts the tile,
    /// or its caller, once it leaves on a cancel. Whichever claims it first
    /// has it, so a tile is never encoded after its caller left, and a
    /// caller never leaves a tile the GPU is already encoding: that tile is
    /// paid for, and its caller waits for it and caches it (#385).
    #[derive(Clone, Debug, Default)]
    pub struct RequestClaim(Arc<AtomicU8>);

    impl RequestClaim {
        const QUEUED: u8 = 0;
        const STARTED: u8 = 1;
        const ABANDONED: u8 = 2;

        /// The worker's claim: `true` if it may start the tile, `false` if
        /// the caller left.
        pub fn start(&self) -> bool {
            self.claim(Self::STARTED)
        }

        /// The caller's claim: `true` if it may leave, `false` if the worker
        /// already started the tile.
        pub fn abandon(&self) -> bool {
            self.claim(Self::ABANDONED)
        }

        /// Whether the worker started the tile.
        #[cfg(test)]
        pub(super) fn is_started(&self) -> bool {
            self.0.load(Ordering::Acquire) == Self::STARTED
        }

        fn claim(&self, by: u8) -> bool {
            self.0
                .compare_exchange(Self::QUEUED, by, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        }
    }

    /// An image as a `Debug` line shows it, by its size: its pixels would
    /// fill the screen. What every reply and end that carries an image
    /// prints of it.
    struct ImageSize<'a>(&'a RgbaImage);

    impl std::fmt::Debug for ImageSize<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{}x{}", self.0.width(), self.0.height())
        }
    }

    /// The worker's answer to one [`GpuEncodeRequest`].
    pub enum GpuEncodeReply {
        /// The processor ran on the tile.
        Processed {
            /// The request's DDS file, every level written back to back
            /// after the header, or why not.
            result: Result<Vec<u8>, DdsError>,
            /// The stages as far as the tile got.
            timing: GpuTileTiming,
        },
        /// The GPU did not take the tile: the image comes back unchanged for
        /// the caller to encode on the CPU (#420).
        Returned {
            /// The request's image, as it was sent.
            image: RgbaImage,
            /// Why: the GPU's failure, a tile ahead past its deadline, or
            /// its own wait in the queue past the deadline.
            reason: String,
        },
        /// The request's job was cancelled before the worker took it, so the
        /// tile was not encoded (#422).
        Cancelled,
        /// The tile's upload slot went to a demand tile before the worker
        /// came to it (#486): the tile was not begun and comes back to
        /// claim a slot again. A prefetch tile written ahead only.
        Yielded(YieldedTile),
    }

    /// A tile that gave its upload slot to a demand tile (#486): what
    /// [`GpuEncoderChannel::send_tile`] needs to claim a slot again, write
    /// level 0 again and send it again. Not a failure and not a fallback:
    /// the tile is still the GPU's.
    pub struct YieldedTile {
        /// The request's image, as it was sent.
        pub image: RgbaImage,
        /// The DDS file the tile is to be written into, untouched.
        pub output: Vec<u8>,
        /// The tile's place in its unit's waiting tiles, which it keeps: it
        /// is still routed there and not yet taken.
        pub reservation: Option<Reservation>,
    }

    /// What one send of a tile came to ([`GpuEncoderChannel::send_tile`]
    /// sends again after a yield).
    pub(super) enum TileOutcome {
        /// The tile's end: by the worker's answer, or by the channel's own
        /// (a failed GPU, a closed channel, a cancel).
        Answered(TileEnd),
        /// The tile gave its upload slot to a demand tile, before it was
        /// sent or while it was queued.
        Yielded(YieldedTile),
    }

    impl std::fmt::Debug for TileOutcome {
        /// A yielded image by its size: its pixels would fill the screen.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Answered(outcome) => f.debug_tuple("Answered").field(outcome).finish(),
                Self::Yielded(tile) => f
                    .debug_tuple("Yielded")
                    .field(&ImageSize(&tile.image))
                    .finish(),
            }
        }
    }

    impl GpuEncodeReply {
        fn failed(message: impl Into<String>, timing: GpuTileTiming) -> Self {
            Self::Processed {
                result: Err(DdsError::CompressionFailed(message.into())),
                timing,
            }
        }
    }

    impl std::fmt::Debug for GpuEncodeReply {
        /// A returned image by its size: its pixels would fill the screen.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Processed { result, timing } => f
                    .debug_struct("Processed")
                    .field("result", &result.as_ref().map(Vec::len))
                    .field("timing", timing)
                    .finish(),
                Self::Returned { image, reason } => f
                    .debug_struct("Returned")
                    .field("image", &ImageSize(image))
                    .field("reason", reason)
                    .finish(),
                Self::Cancelled => f.write_str("Cancelled"),
                Self::Yielded(tile) => f
                    .debug_tuple("Yielded")
                    .field(&ImageSize(&tile.image))
                    .finish(),
            }
        }
    }

    /// One tile's work for the worker loop, start to end: the full mip chain
    /// of `image`, compressed level by level into `payload`, largest first,
    /// each level in its slot ([`layout::level_len`] bytes after the ones
    /// before it). The levels must fill `payload` exactly; anything else is
    /// an error (#423).
    ///
    /// Implementations fill the stages of `timing` they perform; the loop
    /// owns `queue_wait`, `process` and `overlapped`. A processor should give up at
    /// `deadline` (the loop's [`HangRule`]), as [`WgpuTileProcessor`] does by
    /// giving its poll what remains of it; the loop counts a call
    /// that ends at or past it as a miss either way, and an error in time as
    /// one too. A panic is caught by the loop (see `try_spawn_unit_worker`).
    ///
    /// Every `TileProcessor` is a [`PipelinedProcessor`] of depth one: the
    /// loop runs each tile start to end before it takes the next, as before
    /// #425. The loop's tests and the processors that panic, fail or wait on
    /// a gate are written this way.
    ///
    /// Must be `Send`: the loop moves it onto the worker's thread, where it
    /// stays.
    pub trait TileProcessor: Send {
        /// Compresses `levels` mip levels of `image` in `format` into
        /// `payload`, giving up at `deadline`, and fills the stages of
        /// `timing` it performs.
        fn process(
            &mut self,
            image: RgbaImage,
            format: DdsFormat,
            levels: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError>;

        /// The BC1 kernels the processor can run, for the start trial to
        /// choose from (#484); empty when it has one.
        fn kernels(&self) -> Vec<Bc1Kernel> {
            Vec::new()
        }

        /// Runs `kernel` from the next tile on. Called only with no tile in
        /// flight, and only with a kernel [`kernels`](Self::kernels) lists.
        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            let _ = kernel;
        }
    }

    /// The worker's processor seam in two phases (#425): [`begin`] starts a
    /// tile and returns at once, [`finish`] waits for it and writes its
    /// payload. Up to [`DEPTH`] tiles can be begun and not yet finished, so
    /// the worker can prepare and submit the next tile while the GPU runs
    /// the one before (`next_begin` says when it does). Tiles are
    /// finished in the order they were begun.
    ///
    /// The loop keeps each tile's image until its finish (a begun tile the
    /// GPU never finished is handed back with it, #420) and gives it to
    /// [`finish`]; [`abandon`] ends a begun tile that will not be finished:
    /// the tile ahead of it ran late or failed the GPU.
    ///
    /// A [`TileProcessor`] is one of depth one, all its work in `finish`.
    /// [`WgpuTileProcessor`] is of depth two, a resource set per tile.
    ///
    /// [`begin`]: Self::begin
    /// [`finish`]: Self::finish
    /// [`abandon`]: Self::abandon
    /// [`DEPTH`]: Self::DEPTH
    pub trait PipelinedProcessor: Send {
        /// What a begun tile carries to its finish.
        type InFlight;

        /// Tiles that can be begun and not finished at once: at least one.
        const DEPTH: usize;

        /// Starts `levels` mip levels of `image` in `format`, into a payload
        /// of `payload_len` bytes, giving up at `deadline` (the rule's
        /// deadline from the worker taking it), filling the stages of
        /// `timing` it performs. An error here is the tile's
        /// result, given when its turn to finish comes.
        fn begin(
            &mut self,
            image: &RgbaImage,
            format: DdsFormat,
            levels: usize,
            payload_len: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<Self::InFlight, DdsError>;

        /// Ends a tile [`begin`](Self::begin) started: its payload into
        /// `payload`, by `deadline`, the rule's deadline from when the tile
        /// became the oldest in flight (when the tile ahead of it finished,
        /// if that was after its taking).
        fn finish(
            &mut self,
            tile: Self::InFlight,
            image: RgbaImage,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError>;

        /// Ends a begun tile that will not be finished: its image goes back
        /// to its caller. Must not wait for the GPU.
        fn abandon(&mut self, tile: Self::InFlight);

        /// The BC1 kernels the processor can run, for the start trial to
        /// choose from (#484); empty when it has one.
        fn kernels(&self) -> Vec<Bc1Kernel> {
            Vec::new()
        }

        /// Runs `kernel` from the next tile on. Called only with no tile in
        /// flight, and only with a kernel [`kernels`](Self::kernels) lists.
        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            let _ = kernel;
        }

        /// The processor's upload slots (#486), when its callers write level
        /// 0 themselves; `None` when its worker writes it.
        fn upload_slots(&self) -> Option<Arc<UploadSlots>> {
            None
        }

        /// Publishes every upload slot, free and mapped (#486). Called once,
        /// after the start trial and before the first tile.
        fn publish_slots(&mut self) -> Result<(), DdsError> {
            Ok(())
        }

        /// [`begin`](Self::begin) for a tile whose caller already wrote level
        /// 0 into `slot` (#486): the processor takes the slot over with the
        /// tile and publishes it again when the tile is over. The default,
        /// for a processor without slots, gives the slot back and begins as
        /// `begin` does.
        ///
        /// An `Err` is the tile's result, as for `begin`, and the loop never
        /// calls [`abandon`](Self::abandon) for a tile whose begin failed: a
        /// processor that has taken the slot over and returns `Err` must
        /// publish it again (or release it) itself, or the slot is lost.
        #[allow(clippy::too_many_arguments)] // `begin`'s, and the slot
        fn begin_written(
            &mut self,
            slot: SlotClaim,
            image: &RgbaImage,
            format: DdsFormat,
            levels: usize,
            payload_len: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<Self::InFlight, DdsError> {
            drop(slot);
            self.begin(image, format, levels, payload_len, deadline, timing)
        }
    }

    /// A [`TileProcessor`] runs each tile start to end in `finish`; its
    /// `begin` keeps the format and level count for it.
    impl<P: TileProcessor> PipelinedProcessor for P {
        type InFlight = (DdsFormat, usize);
        const DEPTH: usize = 1;

        fn begin(
            &mut self,
            _image: &RgbaImage,
            format: DdsFormat,
            levels: usize,
            _payload_len: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
        ) -> Result<Self::InFlight, DdsError> {
            Ok((format, levels))
        }

        fn finish(
            &mut self,
            (format, levels): Self::InFlight,
            image: RgbaImage,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            self.process(image, format, levels, deadline, timing, payload)
        }

        fn abandon(&mut self, _tile: Self::InFlight) {}

        fn kernels(&self) -> Vec<Bc1Kernel> {
            TileProcessor::kernels(self)
        }

        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            TileProcessor::use_kernel(self, kernel);
        }
    }

    /// Whether the worker begins another tile before it finishes the ones
    /// it has begun (#425), and from which lane: `begun` are the lanes of
    /// the tiles begun and not finished, oldest first, `depth` the
    /// processor's [`PipelinedProcessor::DEPTH`]. The one place this is
    /// decided.
    ///
    /// - Never past the depth, and never with nothing begun: the idle
    ///   worker takes its next request by [`next_take`] and waits for one.
    /// - Only a request already queued, by [`next_take`] (demand first): a
    ///   finished tile is never held back for a request that may never
    ///   come.
    /// - Never a second prefetch tile: at most one prefetch tile is in the
    ///   processor at a time, so a demand request that arrives behind
    ///   prefetch work waits for one prefetch tile at most, the bound of
    ///   #421. A demand tile is begun behind anything; a prefetch tile only
    ///   behind demand.
    /// - No prefetch tile while a demand tile is coming (`demand_coming`,
    ///   see [`next_take`]): the worker finishes the tiles it has begun
    ///   and looks again.
    pub(super) fn next_begin(
        depth: usize,
        begun: &[GpuLane],
        demand: QueueState,
        prefetch: QueueState,
        demand_coming: bool,
    ) -> Option<GpuLane> {
        if begun.is_empty() || begun.len() >= depth {
            return None;
        }
        match next_take(demand, prefetch, demand_coming) {
            NextTake::Take(GpuLane::Prefetch) if begun.contains(&GpuLane::Prefetch) => None,
            NextTake::Take(lane) => Some(lane),
            NextTake::Hold | NextTake::Wait | NextTake::End => None,
        }
    }

    /// Sender-side handle for submitting GPU encode requests.
    ///
    /// It takes the full source image and returns the DDS file with every
    /// mipmap level compressed. The GPU worker owns the mipmap iteration,
    /// so a tile is one round trip on the channel.
    ///
    /// A worker that is gone is seen by the caller's send (the request comes
    /// back refused) and, with upload slots (#486), by `claim_slot`
    /// refusals: the slots close at every end of the loop, and a worker that
    /// unwinds fails the health first, so the GPU does not stay healthy for
    /// the session.
    ///
    /// The caller awaits the worker (#422): no thread is parked while its
    /// tile waits. A caller whose job is
    /// cancelled leaves at once, unless the worker already started its tile
    /// ([`RequestClaim`]), which it then waits for; the worker skips a
    /// request whose job was cancelled before it took it.
    ///
    /// An image the GPU does not take comes back for the CPU
    /// ([`TileEnd::Cpu`]): while the worker's `health` is Failed
    /// (never sent), when the channel is closed (the request comes back with
    /// the send error), and when the worker hands it back (#420). A closed
    /// channel while the worker's shutdown token is not cancelled is a
    /// worker that stopped unexpectedly, and fails the health.
    ///
    /// A request that holds an upload slot is sent without waiting: its
    /// channel holds one request per slot. A request without one waits for
    /// room in the channel, which is then its only bound.
    ///
    /// [`send_tile`](Self::send_tile) is the one operation a tile routed
    /// to a GPU goes through: the claim of an upload slot, the caller's
    /// write of level 0, the send, and the claim again for a prefetch tile
    /// written ahead that lent its slot to demand (#486).
    pub struct GpuEncoderChannel {
        sender: mpsc::Sender<GpuEncodeRequest>,
        stats: Arc<GpuEncodeStats>,
        health: SharedGpuHealth,
        /// The worker's shutdown token: a send the worker refuses while it
        /// is not cancelled means the worker stopped unexpectedly.
        shutdown: CancellationToken,
        /// Stamps each request's `sent_at` and times its round trip: the
        /// worker's clock.
        clock: SharedClock,
        /// The worker's upload slots, when callers write level 0 (#486).
        slots: Option<Arc<UploadSlots>>,
        /// The lane the channel serves: what [`send_tile`](Self::send_tile)
        /// claims its slots for.
        lane: GpuLane,
        /// The unit's load and its worker's rule, for the caller's side of
        /// the queue-age valve (#529, [`HangRule::behind_a_late_tile`]):
        /// `None` for a channel no unit watches, whose callers wait for the
        /// worker's valve alone.
        watched: Option<(Arc<GpuUnitLoad>, HangRule)>,
    }

    /// A caller whose request is in the channel, waiting for its reply. It
    /// leaves the request when its job is cancelled, and the same when its
    /// future is dropped while it waits (the guard's drop): nobody is left
    /// to hear the answer.
    struct Queued<'a> {
        claim: &'a RequestClaim,
        /// The request's slot, as its caller knows it.
        slot: Option<&'a SentSlot>,
        /// Cleared once the reply is in, or the caller has left.
        waiting: bool,
    }

    impl Queued<'_> {
        /// The caller leaves its queued request, if the worker has not
        /// started the tile ([`RequestClaim::abandon`]): `true` then. A
        /// prefetch request left in the channel may be held there for a
        /// demand tile, so its slot is freed now and the worker is told to
        /// take the request and drop it (#486). `false`: the worker has
        /// the tile, which it finishes whoever waits.
        fn leave(&mut self) -> bool {
            self.waiting = false;
            let left = self.claim.abandon();
            if let (true, Some(slot)) = (left, self.slot) {
                slot.caller_left();
            }
            left
        }
    }

    impl Drop for Queued<'_> {
        fn drop(&mut self) {
            if self.waiting {
                self.leave();
            }
        }
    }

    /// What became of a request after the send.
    enum Sent {
        /// The channel was full for a request holding an upload slot, which
        /// its slot rules out: the image comes back for the CPU.
        Full(RgbaImage),
        /// The channel was closed: the request came back with the error.
        Refused(RgbaImage),
        /// The worker dropped the reply unanswered.
        Dropped,
        /// The job was cancelled before the worker started the tile, and
        /// the caller left.
        Left,
        /// The slot was given up at its seal: a demand caller waits for it
        /// (#486). Nothing was sent.
        Recalled(YieldedTile),
        /// The GPU was found stuck (#529) while the caller waited: it left,
        /// and its image is the stuck worker's. `started`: the worker had
        /// begun the tile.
        Stuck {
            started: bool,
        },
        /// A demand caller left a request the worker had not begun, behind
        /// a late tile (#529, [`HangRule::behind_a_late_tile`]): its image
        /// is in the channel, which the worker drops when it comes to it.
        BehindALateTile(String),
        Replied(GpuEncodeReply),
    }

    /// Where a GPU channel runs its caller's CPU work (#486): the write of a
    /// tile's level 0 into its upload slot, on the caller's blocking thread
    /// and under the CPU permit the caller holds. The executor's blocking
    /// pool in the service; the calling thread in tests.
    pub trait BlockingWork {
        /// Why the work could not be run: the tile is lost with it.
        type Error;

        /// Runs `work` off the async thread and gives its result.
        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static;
    }

    /// One tile for a GPU, as its caller hands it to
    /// [`GpuEncoderChannel::send_tile`].
    pub struct TileForGpu {
        /// The assembled image: level 0.
        pub image: RgbaImage,
        pub format: DdsFormat,
        /// Mipmap levels to generate, level 0 included.
        pub mipmap_count: usize,
        /// The DDS file to write the chain into, at its exact size, the
        /// header written (#423).
        pub output: Vec<u8>,
        /// The tile's place in the unit's waiting tiles (#475): kept until
        /// the worker has the tile in flight, or the tile ends otherwise.
        pub reservation: Option<Reservation>,
        /// The tile's place in the queue depth, when it waited its turn to
        /// be assembled ([`AssemblyTurn::Assemble`]): it is counted from
        /// that wait. `None`: counted from here.
        pub in_depth: Option<DepthGuard>,
    }

    /// How a tile handed to [`GpuEncoderChannel::send_tile`] ended.
    pub enum TileEnd {
        /// The GPU encoded it: the DDS file.
        Encoded(Vec<u8>),
        /// The CPU's: the image comes back as it was given, and its CPU
        /// encode follows: the caller checks nothing more. Never for a job
        /// already cancelled, except a tile moved at the send
        /// ([`CpuWhy::Sooner`]).
        Cpu {
            /// The image, untouched.
            image: RgbaImage,
            why: CpuWhy,
        },
        /// The job was cancelled before the GPU started the tile, or before
        /// the CPU took over a tile the GPU did not take: nothing was
        /// encoded, as nothing is paid for yet.
        Cancelled,
        /// The GPU took the tile and lost it with its image (#531), and its
        /// job was cancelled by then: it is not built again, as a
        /// [`Cancelled`](Self::Cancelled) tile is not encoded. Counted
        /// `cancelled`. `why` is how the GPU lost it.
        CancelledAfterStart { why: String },
        /// The CPU's, with no image to encode (#531): the GPU took the tile
        /// and failed it, in time or late (an error from its submission,
        /// its readback or validation, or a panic in the worker), so its
        /// image went with it. The caller builds the tile again on the CPU
        /// from its chunks, which it kept for this
        /// (`ChunkRowSource::keep_for_rebuild`): ISPC's bytes, as for
        /// [`Cpu`](Self::Cpu). Never for a job already cancelled. Counted
        /// `fallback`; the GPU's health is judged as before, the failure
        /// being one of [`HangRule`]'s misses. Also the end of a tile whose
        /// caller left a GPU found stuck (#529) with its request in the
        /// channel or in flight.
        Rebuild {
            /// The GPU's error.
            why: String,
        },
    }

    /// Why a tile sent to a GPU is the CPU's after all.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum CpuWhy {
        /// At the send, the CPU was expected to finish first (#475): the
        /// tile never reached the channel. Counted `rerouted`.
        Sooner,
        /// The GPU did not take it, for this reason: it failed or its
        /// worker is gone, the tile waited past the deadline for a slot or
        /// in the queue, its slot could not be written, a tile ahead of it
        /// ran late. Counted `fallback`.
        HandedBack(String),
    }

    impl TileEnd {
        /// The routing record's outcome for a tile that ended this way
        /// ([`send_tile`](GpuEncoderChannel::send_tile) and
        /// [`moved_at_the_send`](GpuEncoderChannel::moved_at_the_send)).
        /// The one statement of how the routing records and a lane's `GPU
        /// encode sample` counters correspond: the channel counts each end
        /// as it decides it, and the record is made from the same end.
        ///
        /// | The tile's end | Record | The lane's counter |
        /// |---|---|---|
        /// | Encoded on the GPU | `Gpu` | a tile |
        /// | The CPU's, moved at the send | `CpuSooner` | `rerouted` |
        /// | The CPU's, handed back | `CpuFallback` | `fallback` |
        /// | Failed on the GPU, built again from its chunks | `CpuFallback` | `fallback` |
        /// | GPU failed before the tile was assembled | `CpuFallback` | `fallback` |
        /// | Cancelled, or failed | none | `cancelled`, `failed` |
        ///
        /// A record is made once the tile is encoded, so a handed-back tile
        /// whose CPU encode fails is a `fallback` with no record. The tile
        /// of the fifth row has no `TileEnd`: it ended in the wait for its
        /// turn to be assembled
        /// ([`wait_to_assemble`](GpuEncoderChannel::wait_to_assemble), a
        /// prefetch tile's, #532), which counted it, and its caller makes
        /// the record once the CPU has built it from its chunks.
        pub fn outcome(&self) -> Option<Outcome> {
            match self {
                Self::Encoded(_) => Some(Outcome::Gpu),
                Self::Cpu {
                    why: CpuWhy::Sooner,
                    ..
                } => Some(Outcome::CpuSooner),
                Self::Cpu {
                    why: CpuWhy::HandedBack(_),
                    ..
                }
                | Self::Rebuild { .. } => Some(Outcome::CpuFallback),
                Self::Cancelled | Self::CancelledAfterStart { .. } => None,
            }
        }
    }

    impl std::fmt::Debug for TileEnd {
        /// An image by its size: its pixels would fill the screen.
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Encoded(file) => f
                    .debug_tuple("Encoded")
                    .field(&format_args!("{} bytes", file.len()))
                    .finish(),
                Self::Cpu { image, why } => f
                    .debug_struct("Cpu")
                    .field("image", &ImageSize(image))
                    .field("why", why)
                    .finish(),
                Self::Cancelled => f.write_str("Cancelled"),
                Self::CancelledAfterStart { why } => f
                    .debug_struct("CancelledAfterStart")
                    .field("why", why)
                    .finish(),
                Self::Rebuild { why } => f.debug_struct("Rebuild").field("why", why).finish(),
            }
        }
    }

    /// What one pass of [`GpuEncoderChannel::send_tile`] came to.
    enum Pass {
        /// The tile's end, or the error it failed with.
        Ended(Result<TileEnd, DdsError>),
        /// The tile gave its slot to a demand tile: it claims again.
        Again(YieldedTile),
    }

    /// What [`GpuEncoderChannel::claim_slot`] came to (#486).
    #[derive(Debug)]
    pub(crate) enum SlotOutcome {
        /// A slot: write level 0 into it, then send it with the tile.
        Claimed(SlotClaim),
        /// This GPU's worker writes level 0 itself.
        NoSlots,
        /// The GPU failed or its worker stopped, for this reason.
        Refused(String),
        /// A demand tile waited for a slot past the worker's deadline, as
        /// this reason says (the queue-age valve, #420): the tile is the
        /// CPU's, and nothing was written. The GPU is not at fault.
        WaitedOut(String),
        /// The job was cancelled while it waited.
        Cancelled,
    }

    /// What a tile's wait for its turn to be assembled came to
    /// ([`GpuEncoderChannel::wait_to_assemble`], #532).
    #[derive(Debug)]
    pub enum AssemblyTurn {
        /// Assemble the tile, then send it, with its place in the queue
        /// depth when the wait took one ([`TileForGpu::in_depth`]): a
        /// prefetch tile's. Dropped, it counts the tile out.
        Assemble(Option<DepthGuard>),
        /// The GPU failed, for this reason, before the tile was assembled:
        /// the tile is the CPU's, to build as a CPU tile is built, no
        /// canvas made. Counted `fallback`, and recorded as any tile its
        /// GPU handed back.
        Cpu(String),
        /// The job was cancelled before the tile was assembled: nothing is
        /// assembled or encoded. Counted `cancelled`.
        Cancelled,
    }

    impl GpuEncoderChannel {
        /// Create a new channel handle wrapping the given sender, with the
        /// health its worker publishes and the token that shuts the worker
        /// down.
        pub fn new(
            sender: mpsc::Sender<GpuEncodeRequest>,
            health: SharedGpuHealth,
            shutdown: CancellationToken,
        ) -> Self {
            Self {
                sender,
                stats: Arc::default(),
                health,
                shutdown,
                clock: Arc::new(SystemClock),
                slots: None,
                lane: GpuLane::Demand,
                watched: None,
            }
        }

        /// The same handle on its unit's `load`, which the unit's watch
        /// thread wakes every [`WATCH_EVERY`] while tiles are in flight,
        /// and its worker's `rule`: a demand caller then leaves a GPU whose
        /// oldest tile is late once its own wait is past the deadline
        /// (#529).
        pub fn watched_by(mut self, load: Arc<GpuUnitLoad>, rule: HangRule) -> Self {
            self.watched = Some((load, rule));
            self
        }

        /// Resolves, with the reason, once this channel's demand tile, which
        /// first asked at `asked_at`, should leave its GPU for the CPU
        /// ([`HangRule::behind_a_late_tile`], #529). Never for prefetch, or
        /// on a channel no unit watches. Looked at when called and again at
        /// each of the watch thread's wake-ups.
        async fn behind_a_late_tile(&self, asked_at: Instant) -> String {
            let Some((load, rule)) = self
                .watched
                .as_ref()
                .filter(|_| self.lane == GpuLane::Demand)
            else {
                return std::future::pending().await;
            };
            loop {
                let woken = load.watched();
                tokio::pin!(woken);
                // Registered before the look, so a wake-up after it is
                // not lost.
                woken.as_mut().enable();
                let now = self.clock.now();
                let waited = now.saturating_duration_since(asked_at);
                let oldest_ran = load
                    .oldest_in_flight_since()
                    .map(|since| now.saturating_duration_since(since));
                if rule.behind_a_late_tile(waited, oldest_ran) {
                    return format!(
                        "waited {} ms behind a GPU tile in flight for {} ms, past the {} ms deadline",
                        waited.as_millis(),
                        oldest_ran.unwrap_or_default().as_millis(),
                        rule.deadline.as_millis()
                    );
                }
                woken.await;
            }
        }

        /// The same handle serving `lane`; a new handle serves demand.
        pub fn on_lane(mut self, lane: GpuLane) -> Self {
            self.lane = lane;
            self
        }

        /// The same handle on its worker's upload slots (#486): callers then
        /// claim one and write level 0 into it.
        pub fn with_upload_slots(mut self, slots: Option<Arc<UploadSlots>>) -> Self {
            self.slots = slots;
            self
        }

        /// Whether the worker was told to shut down.
        pub fn is_shut_down(&self) -> bool {
            self.shutdown.is_cancelled()
        }

        /// An upload slot for a tile of the channel's lane (#486), waiting
        /// for one while the GPU's slots are held, demand first. The wait is
        /// the tile's wait for the GPU: the queue-age valve judges it from
        /// here, first when the tile's turn for a slot comes (`WaitedOut`),
        /// then when the worker takes its request. Nothing is counted here:
        /// [`send_tile`](Self::send_tile) counts what the tile comes to.
        ///
        /// The first step of `send_tile`, and nothing else in production
        /// calls it: it is visible in the crate for the tests that hold a
        /// GPU's slots.
        pub(crate) async fn claim_slot(&self, cancel: &CancellationToken) -> SlotOutcome {
            let Some(slots) = &self.slots else {
                return SlotOutcome::NoSlots;
            };
            if let Some(reason) = self.health.failure() {
                return SlotOutcome::Refused(reason.to_string());
            }
            let asked_at = self.clock.now();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => SlotOutcome::Cancelled,
                claimed = slots.claim(self.lane, asked_at) => match claimed {
                    Ok(slot) => SlotOutcome::Claimed(slot),
                    Err(ClaimRefused::Closed(reason)) => SlotOutcome::Refused(reason),
                    Err(ClaimRefused::WaitedOut { waited, deadline }) => {
                        SlotOutcome::WaitedOut(format!(
                            "waited {} ms for an upload slot, past the GPU's {} ms deadline",
                            waited.as_millis(),
                            deadline.as_millis()
                        ))
                    }
                },
                // A GPU failed while the caller waits: its worker closes
                // the slots as it ends, but a stuck worker never does
                // (#529), so the caller does not wait for that.
                _ = self.health.failed() => SlotOutcome::Refused(
                    self.health.failure().unwrap_or_default().to_string()
                ),
                // A demand tile behind a late one (#529): the queue-age
                // valve on the caller's side, before anything is written.
                reason = self.behind_a_late_tile(asked_at) => SlotOutcome::WaitedOut(reason),
            }
        }

        /// A prefetch tile's turn to be assembled (#532), awaited before
        /// any of the tile is: the wait for one of its unit's
        /// `PREFETCH_ASSEMBLY_AHEAD` places, which `reservation` then keeps
        /// (`Reservation::wait_to_assemble`). A tile that waits holds its
        /// chunks only. A demand tile does not wait: nothing is read or
        /// counted for it here, and it enters the depth in
        /// [`send_tile`](Self::send_tile).
        ///
        /// For a prefetch tile this is the first step of the channel's one
        /// operation, so the tile enters the queue depth here: the tiles
        /// waiting their turn are the lane's backlog. Its place in the
        /// depth comes back with [`AssemblyTurn::Assemble`], for
        /// [`send_tile`](Self::send_tile) to keep to the tile's end, and is
        /// given up here on every other end.
        ///
        /// A tile that ends while it waits is counted by the helpers that
        /// count a tile waiting for a slot, by the same cancel rule
        /// (`is_the_cpus`): a job cancelled meanwhile ends the tile
        /// (`cancelled`); a GPU that fails meanwhile, or had failed
        /// already, leaves the tile to the CPU.
        ///
        /// # Errors
        ///
        /// The worker was shut down while the tile waited: the tile fails,
        /// as one waiting for a slot does (`shut_down`).
        pub async fn wait_to_assemble(
            &self,
            reservation: &mut Reservation,
            cancel: &CancellationToken,
        ) -> Result<AssemblyTurn, DdsError> {
            if self.lane != GpuLane::Prefetch {
                return Ok(AssemblyTurn::Assemble(None));
            }
            // In the depth from here to the tile's end: dropped by every
            // arm but the last, which hands it on.
            let in_depth = self.stats.enter();
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.cancelled();
                    Ok(AssemblyTurn::Cancelled)
                }
                _ = self.shutdown.cancelled() => Err(self.shut_down(SHUT_DOWN.to_string())),
                _ = self.health.failed() => {
                    let reason = self.health.failure().unwrap_or_default().to_string();
                    tracing::debug!(
                        reason = %reason,
                        "GPU encode: the GPU failed before the tile was assembled"
                    );
                    Ok(if self.is_the_cpus(cancel) {
                        AssemblyTurn::Cpu(reason)
                    } else {
                        AssemblyTurn::Cancelled
                    })
                }
                _ = reservation.wait_to_assemble() => Ok(AssemblyTurn::Assemble(Some(in_depth))),
            }
        }

        /// How many requests the channel holds, for tests.
        #[cfg(test)]
        pub(super) fn capacity(&self) -> usize {
            self.sender.max_capacity()
        }

        /// How many requests are in the channel now, for tests.
        #[cfg(test)]
        pub(super) fn queued(&self) -> usize {
            self.sender.max_capacity() - self.sender.capacity()
        }

        /// The same handle on `clock`, which must be its worker's
        /// ([`spawn_tile_worker_with_clock`]): requests are stamped on it, and
        /// the worker measures their wait on it. Production keeps the
        /// default [`SystemClock`]; tests pass a clock they advance.
        pub fn with_clock(mut self, clock: SharedClock) -> Self {
            self.clock = clock;
            self
        }

        /// The GPU's health, as its worker and device publish it: the
        /// dashboard reads it every tick (#420).
        pub fn health(&self) -> &SharedGpuHealth {
            &self.health
        }

        /// The stage timings of the tiles answered through this channel,
        /// the requests that failed, were handed back or were cancelled,
        /// and its queue depth. Someone must take its samples
        /// ([`GpuEncodeStats::take_sample`]); in the service the per-minute
        /// log does.
        pub fn stats(&self) -> &Arc<GpuEncodeStats> {
            &self.stats
        }

        /// A tile routed here that the check at the send moved to the CPU
        /// (#475): by the time it was assembled the CPU was expected to
        /// finish first. It never reaches the channel: counted `rerouted`,
        /// and encoded whatever its job (#385: it is being built for the
        /// cache). The caller drops the tile's place before that encode.
        pub fn moved_at_the_send(&self, image: RgbaImage) -> TileEnd {
            self.stats.record_rerouted();
            TileEnd::Cpu {
                image,
                why: CpuWhy::Sooner,
            }
        }

        /// Encodes one tile on this channel's GPU, start to end (#475,
        /// #486): the one operation a tile sent to a GPU goes through.
        ///
        /// 1. A slot is claimed for the channel's lane, waiting for one
        ///    behind the callers before it, demand first.
        /// 2. Level 0 is written into the slot through `blocking`, on the
        ///    caller's thread and under its CPU permit.
        /// 3. The slot is sealed, the request sent, and the worker's answer
        ///    awaited: no thread is parked meanwhile (#422).
        ///
        /// A prefetch tile whose slot goes to a demand tile at any of these
        /// steps (recalled before or after its write, or taken while its
        /// request is queued) starts again from the claim, which waits until
        /// no demand tile is coming. It is counted `yielded` each time, and
        /// keeps its image, its file and its place on the GPU.
        ///
        /// The operation owns what a tile is counted as, once:
        ///
        /// - **the queue depth**: the tile is in it from its first wait on
        ///   its GPU to its end. That is the first ask for a slot here, or,
        ///   for a prefetch tile, the wait for its turn to be assembled
        ///   ([`wait_to_assemble`](Self::wait_to_assemble)), whose place in
        ///   the depth the tile brings ([`TileForGpu::in_depth`]). So tiles
        ///   waiting their turn, being assembled, waiting for a slot, or
        ///   waiting to claim again, show as the backlog;
        /// - **the cancel rule** ([`is_the_cpus`](Self::is_the_cpus)): a job
        ///   cancelled before the GPU starts its tile ends the tile
        ///   ([`TileEnd::Cancelled`], counted `cancelled`) wherever it is:
        ///   waiting for a slot, waiting to claim again, or queued; a tile
        ///   the GPU does not take is the CPU's ([`CpuWhy::HandedBack`],
        ///   counted `fallback`) unless its job is cancelled by then, and so
        ///   is a tile the GPU took and failed ([`TileEnd::Rebuild`], #531).
        ///   The caller checks nothing more: a [`TileEnd::Cpu`] is encoded,
        ///   a [`TileEnd::Rebuild`] built again from its chunks;
        /// - **the counters**: a tile, `fallback`, `cancelled`, `yielded` or
        ///   `failed`, as it ends ([`moved_at_the_send`] counts the one
        ///   end that comes before it, `rerouted`).
        ///
        /// A GPU found stuck (#529) never answers: a caller waiting for a
        /// slot is refused (its image comes back, [`TileEnd::Cpu`]), and one
        /// whose request is queued or in flight leaves it, started or not,
        /// and ends [`TileEnd::Rebuild`], by the same cancel rule. A caller
        /// waiting for a slot also stops at any other failure of the GPU,
        /// rather than wait for its worker to close the slots. A demand
        /// tile the worker has not begun leaves the same ways, failing
        /// nothing, once its wait is past the deadline behind a late tile
        /// ([`HangRule::behind_a_late_tile`]).
        ///
        /// A slot whose level 0 cannot be written fails the GPU's health: a
        /// set whose mapped buffer is broken would go back to free with the
        /// same memory, and every tile routed there would detour through a
        /// canvas and a CPU encode without ever tripping the health. The
        /// tile itself is the CPU's.
        ///
        /// Dropped at any point, the future frees the tile's slot and its
        /// place and counts the tile out of the depth. A request queued and
        /// not yet begun is left as a cancel leaves it (`Queued`): a
        /// prefetch slot is free at once and the worker takes the request
        /// to drop it. A tile the worker has begun is finished, answering
        /// nobody.
        ///
        /// # Errors
        ///
        /// The outer error is `blocking`'s: the write could not be run, and
        /// the image is lost with it; counted `failed`. The inner one is
        /// the tile's. An unsupported format is refused before any counter
        /// is touched: the tile does not enter the depth here, and a place
        /// in it that the tile brought is given up. A worker shut down and a
        /// reply never sent are each counted `failed`. The GPU's own failure
        /// on the tile is no error: the tile is the CPU's to build again
        /// ([`TileEnd::Rebuild`], #531), counted `fallback`.
        ///
        /// [`moved_at_the_send`]: Self::moved_at_the_send
        pub async fn send_tile<B: BlockingWork>(
            &self,
            tile: TileForGpu,
            cancel: &CancellationToken,
            blocking: &B,
        ) -> Result<Result<TileEnd, DdsError>, B::Error> {
            if let Err(e) = tile.format.ensure_supported() {
                return Ok(Err(e));
            }
            let span = tracing::debug_span!(
                target: "profiling",
                "gpu_encode",
                width = tile.image.width(),
                height = tile.image.height(),
                levels = tile.mipmap_count,
            );
            async {
                let started = self.clock.now();
                let TileForGpu {
                    image,
                    format,
                    mipmap_count,
                    output,
                    reservation,
                    in_depth,
                } = tile;
                // In the depth to the end, the waits for a slot and to
                // claim again included: from the tile's wait for its turn
                // when it had one, else from this first ask.
                let _in_channel = in_depth.unwrap_or_else(|| self.stats.enter());
                let mut tile = YieldedTile {
                    image,
                    output,
                    reservation,
                };
                loop {
                    match self
                        .pass(tile, format, mipmap_count, started, cancel, blocking)
                        .await?
                    {
                        Pass::Ended(end) => return Ok(end),
                        Pass::Again(again) => tile = again,
                    }
                }
            }
            .instrument(span)
            .await
        }

        /// One pass of [`send_tile`](Self::send_tile): claim, write, seal,
        /// send, await.
        async fn pass<B: BlockingWork>(
            &self,
            tile: YieldedTile,
            format: DdsFormat,
            mipmap_count: usize,
            started: Instant,
            cancel: &CancellationToken,
            blocking: &B,
        ) -> Result<Pass, B::Error> {
            let YieldedTile {
                image,
                output,
                reservation,
            } = tile;
            let ended = |end: TileEnd| Ok(Pass::Ended(Ok(end)));
            let slot = match self.claim_slot(cancel).await {
                SlotOutcome::Claimed(slot) => Some(slot),
                SlotOutcome::NoSlots => None,
                SlotOutcome::Cancelled => return ended(self.cancelled()),
                // The worker was shut down: the tile fails, as a request
                // still queued then does.
                SlotOutcome::Refused(reason) if self.is_shut_down() => {
                    return Ok(Pass::Ended(Err(self.shut_down(reason))));
                }
                // A slot refused by a failed GPU, or a demand tile that
                // waited past the deadline for one: nothing was written.
                SlotOutcome::Refused(reason) | SlotOutcome::WaitedOut(reason) => {
                    tracing::debug!(
                        lane = self.lane.name(),
                        reason = %reason,
                        "GPU encode: no upload slot for the tile"
                    );
                    return ended(self.handed_back(image, reason, cancel));
                }
            };
            let (image, slot) = match slot {
                None => (image, None),
                Some(slot) => {
                    // `None`: the slot was wanted back before the write
                    // started, so nothing was written.
                    let work = move || {
                        let written = (!slot.recalled()).then(|| slot.write(&image));
                        (image, slot, written)
                    };
                    let (image, slot, written) = match blocking.run(work).await {
                        Ok(done) => done,
                        Err(e) => {
                            // The image went with the work, and so did the
                            // slot, which is free again.
                            self.stats.record_failed();
                            return Err(e);
                        }
                    };
                    match written {
                        Some(Ok(())) => (image, Some(slot)),
                        None => {
                            // Dropped, the slot is the waiting demand
                            // caller's.
                            drop(slot);
                            self.stats.record_yielded();
                            return Ok(Pass::Again(YieldedTile {
                                image,
                                output,
                                reservation,
                            }));
                        }
                        Some(Err(e)) => {
                            tracing::warn!(
                                error = %e,
                                lane = self.lane.name(),
                                "Level 0 could not be written into the GPU's upload slot"
                            );
                            drop(slot);
                            let reason = format!("an upload slot could not be written: {e}");
                            self.health.fail(reason.clone());
                            return ended(self.handed_back(image, reason, cancel));
                        }
                    }
                }
            };
            let extras = RequestExtras { reservation, slot };
            let sent = self
                .encode_chain(
                    image,
                    format,
                    mipmap_count,
                    output,
                    cancel.clone(),
                    extras,
                    started,
                )
                .await;
            match sent {
                Ok(TileOutcome::Answered(outcome)) => ended(outcome),
                Ok(TileOutcome::Yielded(tile)) => Ok(Pass::Again(tile)),
                Err(e) => Ok(Pass::Ended(Err(e))),
            }
        }

        /// One request with its slot, sent and awaited, in the queue depth
        /// for as long: what one pass of [`send_tile`](Self::send_tile)
        /// does after the write, for tests that claim and write themselves
        /// to hold a tile between two steps.
        #[cfg(test)]
        pub(super) async fn submit_tile(
            &self,
            image: RgbaImage,
            format: DdsFormat,
            mipmap_count: usize,
            output: Vec<u8>,
            cancel: CancellationToken,
            extras: RequestExtras,
        ) -> Result<TileOutcome, DdsError> {
            let _in_channel = self.stats.enter();
            let started = self.clock.now();
            self.encode_chain(image, format, mipmap_count, output, cancel, extras, started)
                .await
        }

        /// Sends one request to the worker and awaits its answer (#422): one
        /// pass of [`send_tile`](Self::send_tile). The caller holds the
        /// tile's place in the queue depth; `started` is when the tile's
        /// caller first asked, which its round trip is timed from.
        ///
        /// A slot is sealed before its request is sent (#486). A prefetch
        /// slot a demand caller waits for is given up there, and one a
        /// demand caller took while its request was queued is found gone
        /// when the worker comes to it: either way the tile is answered
        /// [`TileOutcome::Yielded`] and counted as `yielded`.
        #[allow(clippy::too_many_arguments)] // a request's parts, and the clock's
        async fn encode_chain(
            &self,
            image: RgbaImage,
            format: DdsFormat,
            mipmap_count: usize,
            output: Vec<u8>,
            cancel: CancellationToken,
            extras: RequestExtras,
            started: Instant,
        ) -> Result<TileOutcome, DdsError> {
            let answered = |outcome| Ok(TileOutcome::Answered(outcome));
            // Refused on the caller's side: the worker never sees it.
            format.ensure_supported()?;
            // A failed GPU takes nothing more: not sent at all.
            if let Some(reason) = self.health.failure() {
                return answered(self.handed_back(image, reason.to_string(), &cancel));
            }
            let sender = &self.sender;

            let (width, height) = image.dimensions();

            // A tile that waited for an upload slot waited from its claim
            // (#486).
            let sent_at = extras
                .slot
                .as_ref()
                .map_or_else(|| self.clock.now(), SlotClaim::asked_at);
            let (mut request, mut resp_rx) =
                GpuEncodeRequest::new(image, format, mipmap_count, output, sent_at, cancel.clone());
            request.reservation = extras.reservation;
            request.slot = extras.slot;
            let claim = request.claim.clone();
            // What the caller keeps of its slot once the claim is in the
            // queued request: to say it left.
            let sent_slot = request.slot.as_ref().map(SlotClaim::sent);

            // The reply wait, once the request is in the channel. Dropped
            // while it waits, the caller leaves its request as a cancel
            // makes it leave (`Queued`).
            let await_reply = async {
                let mut queued = Queued {
                    claim: &claim,
                    slot: sent_slot.as_ref(),
                    waiting: true,
                };
                // Set once a leave found the worker had started the tile:
                // its reply is waited for from then on, unless the GPU is
                // found stuck.
                let mut started = false;
                let reply = loop {
                    tokio::select! {
                        biased;
                        reply = &mut resp_rx => break reply,
                        // Left only if the worker has not started the tile:
                        // a tile already being encoded is paid for (#385),
                        // and its reply is waited for.
                        _ = cancel.cancelled(), if !started => {
                            if queued.leave() {
                                return Sent::Left;
                            }
                            started = true;
                        }
                        // The worker that would answer is stuck (#529): the
                        // caller leaves, started or not, and nobody waits
                        // for the late answer.
                        _ = self.health.stuck() => {
                            let left = queued.leave();
                            return Sent::Stuck { started: started || !left };
                        }
                        // A demand tile behind a late one (#529): it leaves
                        // if the worker has not started it.
                        reason = self.behind_a_late_tile(sent_at), if !started => {
                            if queued.leave() {
                                return Sent::BehindALateTile(reason);
                            }
                            started = true;
                        }
                    }
                };
                queued.waiting = false;
                reply.map_or(Sent::Dropped, Sent::Replied)
            };
            // An early cancel, Full and Closed never publish the request,
            // so the claim is not involved; after `Ok(())` it arbitrates in
            // `await_reply`.
            let sent = if cancel.is_cancelled() {
                Sent::Left
            } else if request.slot.as_mut().is_some_and(|slot| !slot.seal()) {
                // A demand caller waits for this slot, which was not yet
                // sent: dropped here with the rest of the request, it is
                // that caller's.
                let GpuEncodeRequest {
                    image,
                    reservation,
                    slot,
                    output,
                    ..
                } = request;
                drop(slot);
                Sent::Recalled(YieldedTile {
                    image,
                    output,
                    reservation,
                })
            } else {
                match sender.try_send(request) {
                    Ok(()) => await_reply.await,
                    // The send error hands the request back, image and all.
                    Err(mpsc::error::TrySendError::Closed(r)) => Sent::Refused(r.image),
                    // A request holding a slot has its place in the channel,
                    // which holds one request per slot: never, by
                    // construction. Its slot and its reservation are freed
                    // with the rest of the request, here.
                    Err(mpsc::error::TrySendError::Full(r)) if r.slot.is_some() => {
                        Sent::Full(r.image)
                    }
                    // Without a slot the channel is the tile's only bound:
                    // it waits for room. A cancel meanwhile leaves without
                    // sending: the request, image and all, is dropped with
                    // the send.
                    Err(mpsc::error::TrySendError::Full(r)) => {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => Sent::Left,
                            // The request, image and all, goes with the
                            // send: the tile is built again (#529).
                            _ = self.health.stuck() => Sent::Stuck { started: false },
                            sent = sender.send(r) => match sent {
                                Err(mpsc::error::SendError(r)) => Sent::Refused(r.image),
                                Ok(()) => await_reply.await,
                            },
                        }
                    }
                }
            };
            let total = self.clock.now().saturating_duration_since(started);
            let (result, timing) = match sent {
                Sent::Full(image) => {
                    tracing::warn!(
                        width,
                        height,
                        "GPU encode: the channel was full for a tile holding an upload slot; \
                         the tile is encoded on the CPU"
                    );
                    return answered(self.handed_back(image, CHANNEL_FULL.to_string(), &cancel));
                }
                Sent::Refused(image) => {
                    // The worker closes its channel when it is shut down or
                    // after failing the health. Neither: it stopped
                    // unexpectedly (a panic outside the loop's
                    // `catch_unwind`), and the GPU is failed, so the Status
                    // pane stops showing it and no later tile is sent.
                    if !self.shutdown.is_cancelled() {
                        self.health.fail(WORKER_STOPPED);
                    }
                    let reason = self.health.failure().unwrap_or("GPU worker is not running");
                    return answered(self.handed_back(image, reason.to_string(), &cancel));
                }
                Sent::Dropped => {
                    self.stats.record_failed();
                    return Err(DdsError::CompressionFailed(
                        "GPU worker dropped response channel".to_string(),
                    ));
                }
                // Not begun and its job cancelled meanwhile: nothing was paid
                // for.
                Sent::Stuck { started: false } if cancel.is_cancelled() => {
                    return answered(self.cancelled());
                }
                Sent::Stuck { .. } => {
                    let reason = self.health.failure().unwrap_or("GPU stuck").to_string();
                    tracing::debug!(
                        width,
                        height,
                        reason = %reason,
                        "GPU encode: the GPU is stuck; the tile is built again on the CPU"
                    );
                    return answered(self.lost(reason, &cancel));
                }
                Sent::BehindALateTile(reason) => {
                    tracing::debug!(
                        width,
                        height,
                        reason = %reason,
                        "GPU encode: a demand tile behind a late one is built on the CPU"
                    );
                    return answered(self.lost(reason, &cancel));
                }
                Sent::Left | Sent::Replied(GpuEncodeReply::Cancelled) => {
                    tracing::debug!(
                        width,
                        height,
                        "GPU encode: job cancelled before its tile started"
                    );
                    return answered(self.cancelled());
                }
                Sent::Recalled(tile) | Sent::Replied(GpuEncodeReply::Yielded(tile)) => {
                    tracing::debug!(
                        width,
                        height,
                        "GPU encode: tile gave its upload slot to a demand tile"
                    );
                    self.stats.record_yielded();
                    return Ok(TileOutcome::Yielded(tile));
                }
                Sent::Replied(GpuEncodeReply::Returned { image, reason }) => {
                    tracing::debug!(width, height, reason = %reason, "GPU encode: tile handed back");
                    return answered(self.handed_back(image, reason, &cancel));
                }
                Sent::Replied(GpuEncodeReply::Processed { result, timing }) => (result, timing),
            };

            let t = &timing;
            let encoded = result.is_ok();
            if encoded {
                self.stats.record_encoded(t, total);
            }
            let us = |d: Duration| d.as_micros() as u64;
            tracing::debug!(
                width,
                height,
                levels = mipmap_count,
                encoded,
                queue_wait_us = us(t.queue_wait),
                upload_us = us(t.upload),
                gpu_us = us(t.gpu),
                // Absent where the device has no timestamp queries (#476),
                // and the mips for a tile of one level (#424).
                gpu_mips_us = t.gpu_mips.map(us),
                gpu_kernel_us = t.gpu_kernel.map(us),
                readback_us = us(t.readback),
                process_us = us(t.process),
                overlapped = t.overlapped,
                total_us = us(total),
                "GPU encode: tile stages"
            );
            match result {
                Ok(file) => answered(TileEnd::Encoded(file)),
                // Failed with the worker's shutdown (#464): the tile fails
                // with it, as one waiting for a slot does.
                Err(e) if self.is_shut_down() => {
                    self.stats.record_failed();
                    Err(e)
                }
                // The GPU failed the tile it took (#531): its image is
                // gone, and the caller builds it again from its chunks.
                Err(e) => {
                    tracing::debug!(
                        width,
                        height,
                        error = %e,
                        "GPU encode: the GPU failed the tile; it is built again on the CPU"
                    );
                    answered(self.lost(e.to_string(), &cancel))
                }
            }
        }

        /// A tile that waited for its GPU (its turn to be assembled, or an
        /// upload slot) when the worker was shut down, for `reason`: it
        /// fails with the shutdown, as a request still queued then does,
        /// and is counted `failed`.
        fn shut_down(&self, reason: String) -> DdsError {
            self.stats.record_failed();
            DdsError::CompressionFailed(if reason == SHUT_DOWN {
                reason
            } else {
                format!("{SHUT_DOWN}: {reason}")
            })
        }

        /// A job cancelled before the GPU started its tile: counted, and
        /// nothing encoded. One half of the cancel rule
        /// ([`is_the_cpus`](Self::is_the_cpus) is the other).
        fn cancelled(&self) -> TileEnd {
            self.stats.record_cancelled();
            TileEnd::Cancelled
        }

        /// Whether a tile the GPU did not take, or took and lost with its
        /// image (#531), is the CPU's, counted. The cancel rule for such a
        /// tile, stated here and nowhere else: it is the CPU's (`true`, a
        /// `fallback`), unless
        /// its job is already cancelled, when nothing is encoded (`false`,
        /// `cancelled`), since a CPU encode is no more paid for than the
        /// GPU's was. A `true` is always followed by the tile's CPU encode:
        /// the caller does not ask again.
        ///
        /// The rule's other cases: a job cancelled before the GPU started
        /// its tile is [`cancelled`](Self::cancelled); a tile the GPU
        /// started is finished and kept whatever its job (#385); a tile
        /// moved to the CPU at the send is encoded whatever its job, for
        /// the cache ([`moved_at_the_send`](Self::moved_at_the_send)).
        fn is_the_cpus(&self, cancel: &CancellationToken) -> bool {
            if cancel.is_cancelled() {
                self.stats.record_cancelled();
                false
            } else {
                self.stats.record_fallback();
                true
            }
        }

        /// A tile the GPU took and lost with its image, for `reason` (#531),
        /// ended and counted by the cancel rule
        /// ([`is_the_cpus`](Self::is_the_cpus)): the CPU's to build again
        /// from its chunks, a `fallback`, or, its job cancelled, not built
        /// again ([`TileEnd::CancelledAfterStart`], `cancelled`).
        fn lost(&self, reason: String, cancel: &CancellationToken) -> TileEnd {
            if self.is_the_cpus(cancel) {
                TileEnd::Rebuild { why: reason }
            } else {
                TileEnd::CancelledAfterStart { why: reason }
            }
        }

        /// An image the GPU did not take, ended and counted by the cancel
        /// rule ([`is_the_cpus`](Self::is_the_cpus)): the CPU's, handed
        /// back for `reason`, a `fallback`, or `Cancelled`.
        fn handed_back(
            &self,
            image: RgbaImage,
            reason: String,
            cancel: &CancellationToken,
        ) -> TileEnd {
            if self.is_the_cpus(cancel) {
                TileEnd::Cpu {
                    image,
                    why: CpuWhy::HandedBack(reason),
                }
            } else {
                TileEnd::Cancelled
            }
        }
    }

    // =========================================================================
    // Full-tile processing internals
    // =========================================================================

    /// Runs `f`, adding its wall time to `stage` inside `span` (target
    /// `profiling`, so `run --profile` shows it).
    fn timed<T>(stage: &mut Duration, span: tracing::Span, f: impl FnOnce() -> T) -> T {
        let _entered = span.entered();
        let start = Instant::now();
        let out = f();
        *stage += start.elapsed();
        out
    }

    /// A buffer map's answer: sent by wgpu's callback during the device
    /// poll that sees the buffer's last submission complete.
    type MapAnswer = std::sync::mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>;

    /// Asks for `slice` to be mapped in `mode` once the GPU is done with
    /// it; the answer comes during a later device poll.
    fn map(slice: wgpu::BufferSlice<'_>, mode: wgpu::MapMode) -> MapAnswer {
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(mode, move |r| {
            let _ = tx.send(r);
        });
        rx
    }

    /// The kernel timer's pass for the BC1 kernel, every level (#476).
    const BC1_PASS: u32 = 0;
    /// The kernel timer's pass for the mip chain, every level below level 0
    /// (#424). Recorded only for a tile of more than one level.
    const MIP_PASS: u32 = 1;

    /// The GPU resources of one tile size, kept across tiles (#423):
    ///
    /// - the upload buffer, persistently mapped (#424): written at creation
    ///   and after each tile, mapped again for the next with the tile's
    ///   submission, so a tile's level 0 goes straight into it, with no
    ///   staging buffer made per call as `queue.write_texture` makes;
    /// - the chain's level textures and the mip shader's bind groups
    ///   ([`MipChain`]);
    /// - the output buffer the BC1 kernel writes every level into, at its
    ///   offset in the DDS payload, and the readback buffer it is copied to,
    ///   each the size of the full chain's blocks, and the BC1 kernel's bind
    ///   group for every level;
    /// - the kernel timer, a timestamp pair for the BC1 pass and one for the
    ///   mip pass, on a device with timestamp queries (#476).
    ///
    /// Held for the session: every tile of a session is the same size, so
    /// they are made once, and again only after a failed tile
    /// ([`AfterTile`]).
    struct TileResources {
        width: u32,
        height: u32,
        format: DdsFormat,
        chain: MipChain,
        upload: wgpu::Buffer,
        upload_row_bytes: u32,
        /// The upload buffer's pending map, asked for after its last tile's
        /// submission; `None` while it is mapped (from its creation, or once
        /// a pending map answered).
        upload_map: Option<MapAnswer>,
        /// This set's last submission, the one `upload_map` waits on: the
        /// upload buffer's poll waits for it alone, never for the other
        /// set's tile in flight (#425).
        last_submission: Option<wgpu::SubmissionIndex>,
        output: wgpu::Buffer,
        bc1: Vec<wgpu::BindGroup>,
        readback: wgpu::Buffer,
        timer: Option<KernelTimer>,
    }

    impl TileResources {
        fn new(
            device: &wgpu::Device,
            queue: &wgpu::Queue,
            mips: &MipPipeline,
            bc1: &Bc1Encoder,
            width: u32,
            height: u32,
            format: DdsFormat,
        ) -> Self {
            let chain = MipChain::new(device, queue, mips, width, height, format);
            let level0 = chain.plan()[0];
            let upload_row_bytes = upload_row_bytes(level0.padded_width);
            let upload = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tile-upload"),
                size: u64::from(upload_row_bytes) * u64::from(level0.padded_height),
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            });
            // The full chain's blocks: a shorter chain uses a prefix.
            let size = chain_bytes(chain.plan()) as u64;
            let output = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tile-output"),
                size,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("tile-readback"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let bc1 = bc1.bind_chain(device, queue, &chain, &output);
            Self {
                width,
                height,
                format,
                chain,
                upload,
                upload_row_bytes,
                upload_map: None,
                last_submission: None,
                output,
                bc1,
                readback,
                timer: KernelTimer::new(device, queue, MIP_PASS + 1),
            }
        }

        /// Whether the upload buffer is mapped, without waiting: a pending
        /// map that has answered `Ok` counts as done.
        fn upload_ready(&mut self) -> bool {
            match &self.upload_map {
                None => true,
                Some(pending) => match pending.try_recv() {
                    Ok(Ok(())) => {
                        self.upload_map = None;
                        true
                    }
                    _ => false,
                },
            }
        }

        fn fits(&self, width: u32, height: u32, format: DdsFormat) -> bool {
            (self.width, self.height, self.format) == (width, height, format)
        }

        /// Waits, until `deadline`, for the upload buffer's map: asked for
        /// with this set's last submission, it is complete once that tile's
        /// poll returned, so this normally finds it done. If not, it polls
        /// for that submission only.
        fn upload_mapped(
            &mut self,
            device: &wgpu::Device,
            deadline: Instant,
        ) -> Result<(), DdsError> {
            let Some(pending) = &self.upload_map else {
                return Ok(());
            };
            let answer = match pending.try_recv() {
                Ok(answer) => answer,
                Err(_) => {
                    device
                        .poll(wgpu::PollType::Wait {
                            submission_index: self.last_submission.clone(),
                            timeout: Some(deadline.saturating_duration_since(Instant::now())),
                        })
                        .map_err(|e| {
                            DdsError::CompressionFailed(format!(
                                "GPU poll for the upload buffer failed: {e}"
                            ))
                        })?;
                    pending.try_recv().map_err(|_| {
                        DdsError::CompressionFailed(
                            "the upload buffer's map did not complete".to_string(),
                        )
                    })?
                }
            };
            answer.map_err(|e| {
                DdsError::CompressionFailed(format!("upload buffer mapping failed: {e}"))
            })?;
            self.upload_map = None;
            Ok(())
        }
    }

    /// A tile's chain, checked before any GPU work ([`plan_tile`]).
    #[derive(Debug, PartialEq, Eq)]
    pub(super) struct TilePlan {
        format: DdsFormat,
        /// Its levels, as the GPU holds them.
        pub(super) levels: Vec<LevelPlan>,
        /// The payload's length: where the last level ends.
        pub(super) bytes: usize,
    }

    /// The chain of `levels` levels of a `width` x `height` tile in
    /// `format`, refused before any GPU work: an unsupported format, an
    /// empty image, and a chain whose blocks would not fill `payload_len`
    /// bytes exactly (#423). No level, for an empty payload, is a tile with
    /// nothing to do.
    pub(super) fn plan_tile(
        (width, height): (u32, u32),
        format: DdsFormat,
        levels: usize,
        payload_len: usize,
    ) -> Result<TilePlan, DdsError> {
        format.ensure_supported()?;
        if width == 0 || height == 0 {
            return Err(DdsError::InvalidDimensions(width, height));
        }
        let levels = chain_plan(width, height, levels, format);
        let bytes = chain_bytes(&levels);
        if bytes != payload_len {
            return Err(DdsError::CompressionFailed(format!(
                "the mipmap chain filled {bytes} of the {payload_len}-byte payload"
            )));
        }
        Ok(TilePlan {
            format,
            levels,
            bytes,
        })
    }

    /// Resource sets of [`WgpuTileProcessor`]: one per tile in flight
    /// (#425), so two tiles can be begun at once.
    const RESOURCE_SETS: usize = 2;

    /// The resource set a tile begins on: the first one no begun tile
    /// holds, `None` when every set is busy (never, while the loop keeps to
    /// [`PipelinedProcessor::DEPTH`]). The first set serves every tile of a
    /// serial run, so the second is made only once tiles overlap.
    pub(super) fn free_set(busy: [bool; RESOURCE_SETS]) -> Option<usize> {
        busy.iter().position(|&b| !b)
    }

    /// A tile whose work is submitted ([`WgpuTileProcessor`]'s `begin`),
    /// for `finish` to wait for and copy out.
    struct Submitted {
        index: wgpu::SubmissionIndex,
        /// The chain's blocks: the payload's length.
        bytes: usize,
        readback: MapAnswer,
        /// The kernel timer's map and how many passes it resolved.
        timer: Option<(MapAnswer, u32)>,
    }

    /// Where a tile's level 0 comes from (#486).
    #[derive(Clone, Copy)]
    enum Level0Source<'a> {
        /// The worker writes the image into the set's upload buffer.
        Image(&'a RgbaImage),
        /// The caller already wrote it there, through its slot.
        Written { width: u32, height: u32 },
    }

    impl Level0Source<'_> {
        fn dimensions(&self) -> (u32, u32) {
            match self {
                Self::Image(image) => image.dimensions(),
                Self::Written { width, height } => (*width, *height),
            }
        }
    }

    /// A resource set's upload buffer as a caller's slot (#486): mapped
    /// when published, written by the caller, unmapped by the worker when
    /// it begins the tile. It holds the buffer handle, so the mapped range
    /// it writes is valid for as long as the buffer stays mapped, which is
    /// until the worker takes the slot over.
    ///
    /// With one exception, which is wgpu's: a poll or a submit that finds
    /// the device lost or destroyed, and idle, frees every buffer of the
    /// device, mapped or not, whatever views are out (wgpu-core 30,
    /// `Device::maintain`). No caller is writing a slot when that happens:
    ///
    /// - once the unit serves, only the worker's thread calls its device,
    ///   and a device is lost only inside such a call, where the
    ///   device-lost callback fails the GPU before the call returns;
    ///   XEarthLayer never destroys a device;
    /// - after that the worker calls the device again only to finish a
    ///   tile already in flight when another tile's begin lost it, and
    ///   both slots are then the worker's.
    ///
    /// So nothing else may poll or submit on a unit's device, and nothing
    /// may destroy it, while a caller can hold a slot.
    struct WgpuUploadTarget {
        buffer: wgpu::Buffer,
        row_bytes: u32,
        padded: (u32, u32),
        size: (u32, u32),
    }

    impl crate::dds::gpu_upload::UploadTarget for WgpuUploadTarget {
        fn write(&self, image: &RgbaImage) -> Result<(), DdsError> {
            if image.dimensions() != self.size {
                return Err(DdsError::CompressionFailed(format!(
                    "a {}x{} image for a {}x{} upload slot",
                    image.width(),
                    image.height(),
                    self.size.0,
                    self.size.1
                )));
            }
            let mut view = self.buffer.slice(..).get_mapped_range_mut().map_err(|e| {
                DdsError::CompressionFailed(format!("upload slot unavailable: {e}"))
            })?;
            write_level0(
                image,
                self.padded.0,
                self.padded.1,
                self.row_bytes,
                |at, data| view.slice(at..at + data.len()).copy_from_slice(data),
            );
            Ok(())
        }
    }

    /// A processor whose callers write level 0 (#486): its slots, their
    /// tile size, and the health a slot that cannot be made again fails.
    struct SlotMode {
        slots: Arc<UploadSlots>,
        size: u32,
        health: SharedGpuHealth,
    }

    /// A tile begun on [`WgpuTileProcessor`]: its resource set and its
    /// submission (`None` for a chain of no level).
    pub struct WgpuTile {
        pub(super) set: usize,
        submitted: Option<Submitted>,
    }

    /// The production [`PipelinedProcessor`], of depth two (#425): the GPU
    /// device, its queue, the BC1 kernel's and the mip shader's pipelines, owned by the worker thread, and two resource sets
    /// (#423), each the resources of the tile size it last encoded, one per
    /// tile in flight.
    ///
    /// With [`with_upload_slots`](Self::with_upload_slots), both sets are
    /// made before the first tile and their upload buffers are callers'
    /// slots (#486): the worker records and submits, and makes a set's
    /// resources again only after a failed or abandoned tile.
    pub struct WgpuTileProcessor {
        device: wgpu::Device,
        queue: wgpu::Queue,
        mips: MipPipeline,
        bc1: Bc1Encoder,
        sets: [Option<TileResources>; RESOURCE_SETS],
        /// Which sets a begun tile holds.
        busy: [bool; RESOURCE_SETS],
        /// Kernel timers dropped after an unmapped readback (#476): the
        /// first is logged at warn, the rest at debug.
        timer_drops: u32,
        /// Its upload slots, when callers write level 0 (#486).
        slots: Option<SlotMode>,
        /// Whether the slots are published: from then on every tile comes
        /// with one.
        published: bool,
    }

    impl WgpuTileProcessor {
        /// The processor for `device`, building the mip chain with the CPU
        /// chain's filter ([`gpu_filter`]).
        pub fn new(device: wgpu::Device, queue: wgpu::Queue, kernel: Bc1Kernel) -> Self {
            let mips = MipPipeline::new(&device, &queue, gpu_filter());
            let bc1 = Bc1Encoder::new(kernel, &device, &queue);
            tracing::debug!(kernel = ?bc1.kernel(), "GPU BC1 kernel");
            Self {
                device,
                queue,
                mips,
                bc1,
                sets: Default::default(),
                busy: [false; RESOURCE_SETS],
                timer_drops: 0,
                slots: None,
                published: false,
            }
        }

        /// The same processor with its two resource sets' upload buffers
        /// as callers' slots, for `size` x `size` tiles (#486). A set that
        /// cannot be made again after a failed tile fails `health`.
        pub fn with_upload_slots(mut self, size: u32, health: SharedGpuHealth) -> Self {
            self.slots = Some(SlotMode {
                slots: UploadSlots::new(RESOURCE_SETS),
                size,
                health,
            });
            self
        }

        /// Publishes set `set` at the slot size, never waiting: a kept set
        /// whose upload buffer is mapped is published as it is, a missing
        /// one, another size or one whose map has not answered is made
        /// again (error scopes around the creation: a set that failed to be
        /// made is never published, #486).
        fn republish(&mut self, set: usize) -> Result<(), DdsError> {
            let Some(mode) = &self.slots else {
                return Ok(());
            };
            let (size, slots) = (mode.size, Arc::clone(&mode.slots));
            let Self {
                device,
                queue,
                mips,
                bc1,
                sets,
                ..
            } = self;
            let resources = &mut sets[set];
            let fits = resources
                .as_ref()
                .is_some_and(|r| r.fits(size, size, DdsFormat::BC1));
            let keep = fits && resources.as_mut().is_some_and(|r| r.upload_ready());
            if fits && !keep {
                // In steady state `finish`'s poll has answered the map, so
                // this never shows; if it does, every tile pays a re-make.
                tracing::debug!(
                    set,
                    "GPU upload slot set re-made: its upload buffer's map had not answered Ok"
                );
            }
            if !keep {
                *resources = None;
                let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
                let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
                let made = TileResources::new(device, queue, mips, bc1, size, size, DdsFormat::BC1);
                let validation = pollster::block_on(validation.pop());
                let oom = pollster::block_on(oom.pop());
                if let Some(e) = validation.or(oom) {
                    return Err(DdsError::CompressionFailed(format!(
                        "GPU resources for an upload slot failed: {e}"
                    )));
                }
                *resources = Some(made);
            }
            let resources = resources.as_mut().expect("made above");
            let level0 = resources.chain.plan()[0];
            slots.publish(
                set,
                Arc::new(WgpuUploadTarget {
                    buffer: resources.upload.clone(),
                    row_bytes: resources.upload_row_bytes,
                    padded: (level0.padded_width, level0.padded_height),
                    size: (size, size),
                }),
            );
            Ok(())
        }

        /// Set `set`'s tile is over: its slot is published again. A set
        /// that cannot be made again fails the GPU, whose worker then closes
        /// the slots.
        fn release(&mut self, set: usize) {
            if !self.published {
                return;
            }
            // A failed GPU makes no more sets: the slot stays taken over and
            // the worker's guard closes the slots.
            if self
                .slots
                .as_ref()
                .is_some_and(|mode| mode.health.failure().is_some())
            {
                return;
            }
            if let Err(e) = self.republish(set) {
                if let Some(mode) = &self.slots {
                    mode.health
                        .fail(format!("GPU upload slot could not be made again: {e}"));
                }
            }
        }

        /// Starts a tile planned by [`plan_tile`] on resource set `set`
        /// (#424, #425): writes `image` into that set's upload buffer as
        /// level 0, then records and submits the tile's one submission:
        /// the copy of level 0 into its texture, the mip shader building
        /// every level below it (one pass), the BC1 kernel compressing every
        /// level into its place in the payload (one pass), the copy of the
        /// blocks into the readback buffer and the kernel timer's resolve;
        /// then asks for the readback, the timer and the upload buffer (for
        /// the next tile) to be mapped. Nothing waits for the GPU here.
        fn begin_on(
            &mut self,
            set: usize,
            source: Level0Source<'_>,
            tile: &TilePlan,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<Option<Submitted>, DdsError> {
            let (width, height) = source.dimensions();
            let TilePlan {
                format,
                levels: plan,
                bytes,
            } = tile;
            let (format, bytes) = (*format, *bytes);
            let Some(&level0) = plan.first() else {
                // No level asked for, and an empty payload: nothing to do.
                return Ok(None);
            };

            let Self {
                device,
                queue,
                mips,
                bc1,
                sets,
                ..
            } = self;
            let resources = &mut sets[set];
            if !resources
                .as_ref()
                .is_some_and(|r| r.fits(width, height, format))
            {
                if matches!(source, Level0Source::Written { .. }) {
                    return Err(DdsError::CompressionFailed(
                        "the upload slot's resource set does not fit the tile".to_string(),
                    ));
                }
                timed(
                    &mut timing.upload,
                    tracing::debug_span!(target: "profiling", "gpu_buffers"),
                    || {
                        *resources = Some(TileResources::new(
                            device, queue, mips, bc1, width, height, format,
                        ));
                    },
                );
            }
            let resources = resources.as_mut().expect("made above");

            timed(
                &mut timing.upload,
                tracing::debug_span!(target: "profiling", "gpu_upload"),
                || -> Result<(), DdsError> {
                    if let Level0Source::Image(image) = source {
                        resources.upload_mapped(device, deadline)?;
                        let mut view =
                            resources
                                .upload
                                .slice(..)
                                .get_mapped_range_mut()
                                .map_err(|e| {
                                    DdsError::CompressionFailed(format!(
                                        "upload buffer unavailable: {e}"
                                    ))
                                })?;
                        write_level0(
                            image,
                            level0.padded_width,
                            level0.padded_height,
                            resources.upload_row_bytes,
                            |at, data| view.slice(at..at + data.len()).copy_from_slice(data),
                        );
                    }
                    // Written by the caller otherwise (#486): mapped since it
                    // was published.
                    resources.upload.unmap();
                    Ok(())
                },
            )?;

            let submitted = timed(
                &mut timing.gpu,
                tracing::debug_span!(target: "profiling", "gpu_submit", levels = plan.len()),
                || {
                    let mut encoder =
                        device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("tile"),
                        });
                    let level0_texture = &resources.chain.level(0).texture;
                    encoder.copy_buffer_to_texture(
                        wgpu::TexelCopyBufferInfo {
                            buffer: &resources.upload,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(resources.upload_row_bytes),
                                rows_per_image: Some(level0.padded_height),
                            },
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: level0_texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d::ZERO,
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: level0.padded_width,
                            height: level0.padded_height,
                            depth_or_array_layers: 1,
                        },
                    );
                    let timer = resources.timer.as_ref();
                    let passes = if plan.len() > 1 {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("tile-mips"),
                            timestamp_writes: timer.map(|t| t.pass_writes(MIP_PASS)),
                        });
                        resources.chain.record(mips, &mut pass, plan.len());
                        MIP_PASS + 1
                    } else {
                        BC1_PASS + 1
                    };
                    {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("tile-bc1"),
                            timestamp_writes: timer.map(|t| t.pass_writes(BC1_PASS)),
                        });
                        bc1.record(
                            &mut pass,
                            &resources.bc1,
                            &resources.chain,
                            &resources.output,
                            plan,
                        );
                    }
                    encoder.copy_buffer_to_buffer(
                        &resources.output,
                        0,
                        &resources.readback,
                        0,
                        bytes as u64,
                    );
                    if let Some(timer) = timer {
                        timer.resolve(&mut encoder, passes);
                    }
                    let index = queue.submit(std::iter::once(encoder.finish()));
                    resources.last_submission = Some(index.clone());
                    let readback = map(
                        resources.readback.slice(..bytes as u64),
                        wgpu::MapMode::Read,
                    );
                    let timer = timer.map(|t| (t.map(passes), passes));
                    // Mapped again for the next tile once this one's copy
                    // out of it is done: complete by this tile's poll.
                    resources.upload_map =
                        Some(map(resources.upload.slice(..), wgpu::MapMode::Write));
                    Submitted {
                        index,
                        bytes,
                        readback,
                        timer,
                    }
                },
            );
            tracing::debug!(
                width,
                height,
                levels = plan.len(),
                compressed_bytes = bytes,
                "GPU tile submitted"
            );
            Ok(Some(submitted))
        }

        /// Ends a tile [`begin`](Self::begin) submitted: waits for its
        /// submission until `deadline` (#420), then copies its blocks from
        /// the mapped readback into `payload`, whose length `begin` checked,
        /// and reads its kernel time.
        fn finish_on(
            &mut self,
            set: usize,
            submitted: Submitted,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            let Submitted {
                index,
                bytes,
                readback: readback_map,
                timer: timer_map,
            } = submitted;
            let Self {
                device,
                sets,
                timer_drops,
                ..
            } = self;
            let resources = sets[set]
                .as_mut()
                .expect("a submitted tile's resources are kept until it is finished");

            timed(
                &mut timing.gpu,
                tracing::debug_span!(target: "profiling", "gpu_poll"),
                || {
                    device
                        .poll(wgpu::PollType::Wait {
                            submission_index: Some(index),
                            timeout: Some(deadline.saturating_duration_since(Instant::now())),
                        })
                        .map_err(|e| match e {
                            wgpu::PollError::Timeout => DdsError::CompressionFailed(
                                "GPU poll timed out at the tile's deadline".to_string(),
                            ),
                            e => DdsError::CompressionFailed(format!("GPU poll failed: {e}")),
                        })
                },
            )?;

            timed(
                &mut timing.readback,
                tracing::debug_span!(target: "profiling", "gpu_readback"),
                || -> Result<(), DdsError> {
                    readback_map
                        .try_recv()
                        .map_err(|_| {
                            DdsError::CompressionFailed(
                                "the readback's map did not complete".into(),
                            )
                        })?
                        .map_err(|e| {
                            DdsError::CompressionFailed(format!("buffer mapping failed: {e}"))
                        })?;
                    let slice = resources.readback.slice(..bytes as u64);
                    let data = slice.get_mapped_range().map_err(|e| {
                        DdsError::CompressionFailed(format!("mapped range unavailable: {e}"))
                    })?;
                    // The payload's one copy: the whole chain, straight
                    // into the DDS file (#423, #424).
                    payload.copy_from_slice(&data);
                    drop(data);
                    resources.readback.unmap();
                    Ok(())
                },
            )?;

            if let (Some(timer), Some((mapped, passes))) = (&resources.timer, timer_map) {
                match timer.read(&mapped, passes) {
                    Ok(times) => {
                        timing.gpu_kernel = times.get(BC1_PASS as usize).copied();
                        timing.gpu_mips = times.get(MIP_PASS as usize).copied();
                        if tracing::enabled!(tracing::Level::DEBUG) {
                            let us = |d: Option<Duration>| d.map(|d| d.as_micros() as u64);
                            tracing::debug!(
                                bc1_us = us(timing.gpu_kernel),
                                mips_us = us(timing.gpu_mips),
                                "GPU kernel time"
                            );
                        }
                    }
                    Err(TimerError::Unusable) => {
                        tracing::debug!("GPU kernel timestamps unusable for this tile");
                    }
                    // Its buffer may still be mapped or pending: never
                    // used again. Kernel timing stays off until the
                    // resources are made again (after a failed tile).
                    // Logged at warn the first time only: a driver that
                    // never maps the timer's buffer would otherwise warn
                    // after every failed tile.
                    Err(TimerError::Unmapped(reason)) => {
                        *timer_drops += 1;
                        if *timer_drops == 1 {
                            tracing::warn!(
                                %reason,
                                "GPU kernel timer dropped: its readback did not map; \
                                 no kernel time until the GPU resources are made \
                                 again after a failed tile (reported once)"
                            );
                        } else {
                            tracing::debug!(
                                %reason,
                                drops = *timer_drops,
                                "GPU kernel timer dropped"
                            );
                        }
                        resources.timer = None;
                    }
                }
            }
            Ok(())
        }

        /// One tile, start to end: [`PipelinedProcessor::begin`] then
        /// [`PipelinedProcessor::finish`], as the loop runs a tile with
        /// nothing else in flight. For the hardware tests.
        #[cfg(test)]
        pub(crate) fn process(
            &mut self,
            image: RgbaImage,
            format: DdsFormat,
            mipmap_count: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            let tile = PipelinedProcessor::begin(
                self,
                &image,
                format,
                mipmap_count,
                payload.len(),
                deadline,
                timing,
            )?;
            PipelinedProcessor::finish(self, tile, image, deadline, timing, payload)
        }

        /// Plans a tile and begins it on `set`, which is busy from then
        /// on: what [`PipelinedProcessor::begin`] and
        /// [`PipelinedProcessor::begin_written`] share, whoever wrote
        /// level 0. A tile that cannot be planned or begun leaves the set
        /// without its resources ([`discard`](Self::discard)) and not busy.
        #[allow(clippy::too_many_arguments)] // a tile's parts, and the loop's
        fn begin_planned(
            &mut self,
            set: usize,
            source: Level0Source<'_>,
            format: DdsFormat,
            levels: usize,
            payload_len: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<WgpuTile, DdsError> {
            let planned = plan_tile(source.dimensions(), format, levels, payload_len);
            match planned.and_then(|tile| self.begin_on(set, source, &tile, deadline, timing)) {
                Ok(submitted) => {
                    self.busy[set] = true;
                    Ok(WgpuTile { set, submitted })
                }
                Err(e) => {
                    self.discard(set);
                    Err(e)
                }
            }
        }

        /// Drops set `set`'s resources: the next tile on it makes fresh
        /// ones.
        fn discard(&mut self, set: usize) {
            if self.sets[set].take().is_some() {
                tracing::debug!(
                    set,
                    "GPU worker dropped a resource set after a failed or abandoned tile"
                );
            }
        }
    }

    /// What [`WgpuTileProcessor`] does with the kept [`TileResources`] of
    /// the set a tile ran on once the tile is over ([`AfterTile::of`]): the
    /// other set, and the tile in flight on it, are left alone (#425).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum AfterTile {
        /// Keep them for the next tile of the size (#423).
        Keep,
        /// Drop them: the next tile makes fresh ones.
        Discard,
    }

    impl AfterTile {
        /// Keep after a tile that succeeded, discard after any error.
        ///
        /// A failed tile can leave the readback buffer mapped or with a map
        /// still pending: a poll that timed out returns before the map
        /// completes, and a failed map or mapped range returns before
        /// `unmap`. Every later submit that copies into that buffer then
        /// fails (`BufferStillMapped`), so one late tile became three misses
        /// in a row and turned the GPU off for the session, where fresh
        /// buffers per tile let it recover (#420). Which errors leave it so
        /// is the driver's business: any error discards, and the next tile
        /// pays one allocation, as every tile did before #423.
        pub(super) fn of(outcome: &Result<(), DdsError>) -> Self {
            match outcome {
                Ok(()) => Self::Keep,
                Err(_) => Self::Discard,
            }
        }
    }

    /// Each tile on a resource set of its own (`free_set`); the set is
    /// dropped after a tile that failed ([`AfterTile::of`]) or was
    /// abandoned, and only that set.
    ///
    /// Dropping a set while its tile's work may still be on the GPU is
    /// safe: wgpu-core holds every buffer and texture a submission uses
    /// until that submission completes (its trackers keep a reference) and
    /// destroys the raw resource only when the last reference goes;
    /// dropping a buffer whose map is pending aborts the map, whose
    /// callback then sends into a channel nobody reads.
    impl PipelinedProcessor for WgpuTileProcessor {
        type InFlight = WgpuTile;
        const DEPTH: usize = RESOURCE_SETS;

        fn kernels(&self) -> Vec<Bc1Kernel> {
            Bc1Kernel::ALL.to_vec()
        }

        /// A new kernel's state and fresh resource sets: the native kernel
        /// keeps a bind group per level in each set.
        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            if self.bc1.kernel() == kernel {
                return;
            }
            debug_assert!(
                !self.busy.contains(&true),
                "the kernel is switched with no tile in flight"
            );
            debug_assert!(!self.published, "published targets would be orphaned");
            self.bc1 = Bc1Encoder::new(kernel, &self.device, &self.queue);
            self.sets = Default::default();
            self.busy = [false; RESOURCE_SETS];
            tracing::debug!(kernel = kernel.name(), "GPU BC1 kernel switched");
        }

        fn begin(
            &mut self,
            image: &RgbaImage,
            format: DdsFormat,
            levels: usize,
            payload_len: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<WgpuTile, DdsError> {
            if self.published {
                return Err(DdsError::CompressionFailed(
                    "this GPU takes level 0 through its upload slots (#486)".to_string(),
                ));
            }
            let set = free_set(self.busy).ok_or_else(|| {
                DdsError::CompressionFailed("every GPU resource set is in use".to_string())
            })?;
            let source = Level0Source::Image(image);
            self.begin_planned(set, source, format, levels, payload_len, deadline, timing)
        }

        /// Drops `image` (it went to the GPU in `begin`), waits for the
        /// tile and copies it out.
        fn finish(
            &mut self,
            tile: WgpuTile,
            image: RgbaImage,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            drop(image);
            let WgpuTile { set, submitted } = tile;
            let outcome = match submitted {
                Some(submitted) => self.finish_on(set, submitted, deadline, timing, payload),
                None => Ok(()),
            };
            self.busy[set] = false;
            if AfterTile::of(&outcome) == AfterTile::Discard {
                self.discard(set);
            }
            self.release(set);
            outcome
        }

        /// Creates device resources through `release` outside every
        /// `catch_unwind`: a panic there unwinds the worker, whose guard
        /// fails the GPU, and the processor is dropped during the unwind.
        fn abandon(&mut self, tile: WgpuTile) {
            self.busy[tile.set] = false;
            self.discard(tile.set);
            self.release(tile.set);
        }

        #[allow(clippy::too_many_arguments)]
        fn begin_written(
            &mut self,
            slot: SlotClaim,
            image: &RgbaImage,
            format: DdsFormat,
            levels: usize,
            payload_len: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
        ) -> Result<WgpuTile, DdsError> {
            let set = slot.take_over();
            debug_assert!(!self.busy[set], "a published set holds no tile");
            let (width, height) = image.dimensions();
            let source = Level0Source::Written { width, height };
            let begun =
                self.begin_planned(set, source, format, levels, payload_len, deadline, timing);
            if begun.is_err() {
                // The set the slot was is published again, as after a tile.
                self.release(set);
            }
            begun
        }

        fn upload_slots(&self) -> Option<Arc<UploadSlots>> {
            self.slots.as_ref().map(|mode| Arc::clone(&mode.slots))
        }

        fn publish_slots(&mut self) -> Result<(), DdsError> {
            if self.slots.is_none() {
                return Ok(());
            }
            for set in 0..RESOURCE_SETS {
                self.republish(set)?;
            }
            self.published = true;
            Ok(())
        }
    }

    /// What the worker does with its processor once the loop ends.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Ending {
        /// Drop it, releasing the GPU.
        Release,
        /// Leave it undropped for the rest of the process (see
        /// [`run_worker_loop`]).
        Abandon,
    }

    /// Why the worker loop ended.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum LoopEnd {
        /// The shutdown token was cancelled.
        ShutDown,
        /// Every sender was dropped and the buffered requests were served.
        Closed,
        /// The health was failed from outside the loop: the device was lost.
        DeviceLost,
        /// The processor panicked.
        Panicked,
        /// [`HangRule::misses`] tiles in a row missed; `hung` when any of
        /// them ran late rather than failed in time ([`Misses`]).
        Missed {
            /// Whether any of the misses ran late.
            hung: bool,
        },
        /// The GPU was found stuck (#529): a tile ran past `STUCK_AFTER`,
        /// and its callers left without it. Ended once the call returns.
        Stuck,
        /// The start trial or the upload slots failed, ran late or panicked
        /// (#475, #486): the GPU is failed and never took a tile.
        TrialFailed {
            /// Whether the processor is left undropped: the trial panicked
            /// (nothing is known of the device) or a tile ran late (the GPU
            /// may never finish its work).
            abandon: bool,
        },
    }

    impl LoopEnd {
        /// What becomes of the processor after this end: it is left
        /// undropped after a panic, misses with a late tile among them, a
        /// GPU found stuck (#529) or a start trial that panicked or ran
        /// late (the GPU may never finish its work), and dropped after
        /// every other end: a
        /// shutdown, a closed channel, a device lost (wgpu's wait for the
        /// queue returns at once on a lost device), tiles that all failed
        /// in time and a start trial that failed in time.
        pub(super) fn ending(self) -> Ending {
            match self {
                Self::Panicked
                | Self::Missed { hung: true }
                | Self::Stuck
                | Self::TrialFailed { abandon: true } => Ending::Abandon,
                Self::ShutDown
                | Self::Closed
                | Self::DeviceLost
                | Self::Missed { hung: false }
                | Self::TrialFailed { abandon: false } => Ending::Release,
            }
        }
    }

    /// Why a start trial gave no report.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum TrialError {
        /// The worker was shut down during the trial.
        ShutDown,
        /// The trial gave no figures: a tile ran past the deadline (`hung`:
        /// the GPU may never finish it), every kernel failed in time, or no
        /// tile was timed.
        Failed {
            /// Why.
            reason: String,
            /// Whether a tile ran late.
            hung: bool,
        },
    }

    /// A start trial on `processor` (#475, #484): with each of its kernels,
    /// one tile not counted (it makes the resources), then `trial.runs`
    /// tiles timed on `clock`, one at a time; then the fastest kernel is kept
    /// and reported. A processor with one kernel is timed as it is. The
    /// tile's chain is the full one, in BC1, as the service encodes.
    ///
    /// A kernel whose tile fails in time is left out with a warning and the
    /// trial goes on with the others (the default kernel shipped and works:
    /// one kernel's failure does not take the GPU down).
    ///
    /// # Errors
    ///
    /// A shutdown between tiles; a tile that takes the rule's deadline or
    /// longer (`hung`), failed or not; every kernel failing; a kept median
    /// of zero (no timed tile, or a clock that did not move).
    pub fn run_start_trial<P: PipelinedProcessor>(
        processor: &mut P,
        trial: &StartTrial,
        rule: HangRule,
        clock: &dyn Clock,
        shutdown: &CancellationToken,
    ) -> Result<TrialReport, TrialError> {
        let image = trial.tile.image();
        let (width, height) = image.dimensions();
        let levels = layout::full_chain_levels(width, height);
        let mut payload = vec![0; layout::chain_len(width, height, levels, DdsFormat::BC1)];
        let kernels = processor.kernels();
        let candidates: Vec<Option<Bc1Kernel>> = if kernels.is_empty() {
            vec![None]
        } else {
            kernels.into_iter().map(Some).collect()
        };
        let mut runs = Vec::with_capacity(candidates.len());
        let mut errors = Vec::new();
        'kernels: for kernel in candidates {
            if let Some(kernel) = kernel {
                processor.use_kernel(kernel);
            }
            let mut samples = Vec::with_capacity(trial.runs);
            for run in 0..=trial.runs {
                if shutdown.is_cancelled() {
                    return Err(TrialError::ShutDown);
                }
                let owned = image.clone();
                let started = clock.now();
                let deadline = started + rule.deadline;
                let mut timing = GpuTileTiming::default();
                let tile = processor
                    .begin(
                        image,
                        DdsFormat::BC1,
                        levels as usize,
                        payload.len(),
                        deadline,
                        &mut timing,
                    )
                    .and_then(|tile| {
                        processor.finish(tile, owned, deadline, &mut timing, &mut payload)
                    });
                let took = clock.now().saturating_duration_since(started);
                // Late is judged first, whatever the result: a GPU that
                // stopped making progress answers with an error at the
                // deadline, and its processor must not be dropped.
                if rule.is_late(took) {
                    let result = match &tile {
                        Ok(()) => String::new(),
                        Err(e) => format!(" ({e})"),
                    };
                    return Err(TrialError::Failed {
                        reason: format!(
                            "a trial tile took {} ms, past the {} ms deadline{result}",
                            took.as_millis(),
                            rule.deadline.as_millis()
                        ),
                        hung: true,
                    });
                }
                if let Err(e) = tile {
                    tracing::warn!(
                        kernel = kernel_name(kernel),
                        error = %e,
                        "GPU start trial: kernel left out, its tile failed"
                    );
                    errors.push(format!("{}: {e}", kernel_name(kernel)));
                    continue 'kernels;
                }
                if run > 0 {
                    samples.push(took);
                }
            }
            runs.push(KernelRun {
                kernel,
                median: median(&mut samples),
            });
        }
        let report = TrialReport::from_runs(runs).ok_or_else(|| TrialError::Failed {
            reason: format!("every kernel failed: {}", errors.join("; ")),
            hung: false,
        })?;
        if report.latency().is_zero() {
            return Err(TrialError::Failed {
                reason: "the trial timed no tile".to_string(),
                hung: false,
            });
        }
        if let Some(kernel) = report.kernel() {
            processor.use_kernel(kernel);
        }
        Ok(report)
    }

    /// A start trial on `adapter` (#475), on the calling thread, on a
    /// device of its own: what `xearthlayer diagnostics` reports. By
    /// adapter, not by name, so two GPUs of one model are each measured.
    ///
    /// A trial whose tile ran past the deadline leaves its processor, device
    /// and queue leaked on purpose (#420): `Queue::drop` waits for idle with
    /// no timeout, and a hung GPU would pin the caller.
    ///
    /// # Errors
    ///
    /// No device, or a trial tile that failed.
    pub fn trial_gpu(adapter: &wgpu::Adapter, trial: &StartTrial) -> Result<TrialReport, DdsError> {
        let health = SharedGpuHealth::new();
        let (device, queue) = crate::dds::create_gpu_device(adapter, &health)?;
        let mut processor = WgpuTileProcessor::new(device, queue, Bc1Kernel::default());
        let result = run_start_trial(
            &mut processor,
            trial,
            HangRule::default(),
            &SystemClock,
            &CancellationToken::new(),
        );
        match result {
            Ok(report) => Ok(report),
            Err(e) => {
                if matches!(e, TrialError::Failed { hung: true, .. }) {
                    std::mem::forget(processor);
                }
                Err(DdsError::CompressionFailed(match e {
                    TrialError::ShutDown => "the trial was stopped".to_string(),
                    TrialError::Failed { reason, .. } => reason,
                }))
            }
        }
    }

    /// Before the first tile (#475): the start trial, if the unit has one,
    /// then the unit is ready. `Err` ends the loop before any tile.
    pub(super) fn prepare<P: PipelinedProcessor>(
        processor: &mut P,
        unit: &mut UnitWorker,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        rule: HangRule,
        clock: &dyn Clock,
    ) -> Result<(), LoopEnd> {
        // Taken, so the trial's tile is dropped with `trial` at the end of
        // the block: the worker does not keep it for the session.
        if let Some(trial) = unit.trial.take() {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_start_trial(processor, &trial, rule, clock, shutdown)
            }));
            let report = match outcome {
                Ok(Ok(report)) => report,
                Ok(Err(TrialError::ShutDown)) => return Err(LoopEnd::ShutDown),
                Ok(Err(TrialError::Failed { reason, hung })) => {
                    health.fail(format!("GPU start trial failed: {reason}"));
                    return Err(LoopEnd::TrialFailed { abandon: hung });
                }
                Err(panic) => {
                    let message = crate::panic::panic_message(panic.as_ref());
                    health.fail(format!("GPU start trial panicked: {message}"));
                    return Err(LoopEnd::TrialFailed { abandon: true });
                }
            };
            let ms = |d: Duration| (d.as_secs_f64() * 1e5).round() / 100.0;
            for run in &report.runs {
                tracing::info!(
                    device = %unit.device,
                    kernel = kernel_name(run.kernel),
                    median_ms = ms(run.median),
                    "GPU start trial"
                );
            }
            tracing::info!(
                device = %unit.device,
                kernel = kernel_name(report.kernel()),
                latency_ms = ms(report.latency()),
                "GPU start trial: kernel kept"
            );
            unit.load.latency.seed(report.latency());
            unit.load.period.seed(report.latency());
        }
        let published =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| processor.publish_slots()));
        match published {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                health.fail(format!("GPU upload slots could not be made: {e}"));
                return Err(LoopEnd::TrialFailed { abandon: false });
            }
            Err(panic) => {
                let message = crate::panic::panic_message(panic.as_ref());
                health.fail(format!("GPU upload slots panicked: {message}"));
                return Err(LoopEnd::TrialFailed { abandon: true });
            }
        }
        unit.load.mark_ready();
        Ok(())
    }

    /// Fails every queued request with the shutdown, releasing its place:
    /// what a shutdown always does with the queue.
    fn fail_queue_at_shutdown(queues: &mut WorkerQueues) {
        let failed = queues.drain(|mut request| {
            request.release_places();
            let _ = request
                .response
                .send(GpuEncodeReply::failed(SHUT_DOWN, GpuTileTiming::default()));
        });
        if failed > 0 {
            tracing::debug!(failed, "GPU worker failed its queue at shutdown");
        }
    }

    /// Answers the queue when the loop ends before its first tile: failed
    /// at a shutdown, as [`Serving`] fails it, else handed back.
    fn end_before_serving(queues: &mut WorkerQueues, end: LoopEnd, health: &SharedGpuHealth) {
        if end == LoopEnd::ShutDown {
            fail_queue_at_shutdown(queues);
        } else {
            hand_back_all(queues, health.failure().unwrap_or("GPU start trial failed"));
        }
    }

    /// The worker loop, on the worker's thread; [`try_spawn_unit_worker`] says
    /// what ends it and how each request is answered.
    ///
    /// When the GPU failed by a hang or a panic, the processor is leaked
    /// rather than dropped (#420, [`LoopEnd::ending`]). Dropping
    /// [`WgpuTileProcessor`] drops the last handles to its device and queue,
    /// and wgpu-core's `Queue` drop waits for the GPU to go idle with no
    /// timeout: on a GPU that stopped making progress that pins this thread
    /// for good, and the runtime's drop at exit waits for it, so XEarthLayer
    /// could not quit. The same drop panics on any error but a lost device,
    /// outside the loop's `catch_unwind`, and after a panic nothing is known
    /// of the device. The GPU is never used again in the session, and the
    /// process's exit reclaims what is leaked.
    pub(super) fn run_worker_loop<P: PipelinedProcessor>(
        mut processor: P,
        mut queues: WorkerQueues,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        rule: HangRule,
        clock: SharedClock,
        mut unit: UnitWorker,
    ) -> LoopEnd {
        // Closes the slots on every way out of the loop, an unwind included.
        let closing = CloseSlots {
            slots: processor.upload_slots(),
            health: health.clone(),
        };
        // The queue-age valve is applied at the grant too (#420, #486), by
        // this loop's rule on its clock: given before a slot is published.
        if let Some(slots) = &closing.slots {
            slots.judge_waits(rule, Arc::clone(&clock));
        }
        let end = match prepare(&mut processor, &mut unit, &shutdown, &health, rule, &*clock) {
            Ok(()) => serve(
                &mut processor,
                &mut queues,
                &shutdown,
                &health,
                rule,
                &*clock,
                &unit.load,
            ),
            Err(end) => {
                end_before_serving(&mut queues, end, &health);
                end
            }
        };
        // Callers waiting for a slot, and every later one, are answered
        // (#486): with the GPU's failure, or the shutdown.
        drop(closing);
        tracing::info!(?end, "GPU pipeline worker shutting down");
        match ending_of(end, &health) {
            Ending::Release => drop(processor),
            Ending::Abandon => {
                tracing::debug!("GPU worker leaves the failed GPU's device undropped");
                std::mem::forget(processor);
            }
        }
        end
    }

    /// What becomes of the processor once the loop has ended with `end`: as
    /// [`LoopEnd::ending`] says, except that a GPU found stuck (#529) is
    /// always left undropped, whatever ended the loop. The stuck rule runs
    /// outside the worker, so the loop can have ended for another reason
    /// (the GPU's failure seen as a lost device, a shutdown) in the moment
    /// the GPU was found stuck, and dropping a hung device can wait for
    /// good.
    pub(super) fn ending_of(end: LoopEnd, health: &SharedGpuHealth) -> Ending {
        if health.is_stuck() {
            Ending::Abandon
        } else {
            end.ending()
        }
    }

    /// Closes a worker's upload slots when dropped (#486): the loop's end,
    /// whatever it was, answers the callers waiting for a slot, which sit
    /// before the queue and so are not seen by its valve.
    pub(super) struct CloseSlots {
        pub(super) slots: Option<Arc<UploadSlots>>,
        pub(super) health: SharedGpuHealth,
    }

    impl Drop for CloseSlots {
        fn drop(&mut self) {
            if let Some(slots) = &self.slots {
                // A worker that unwinds is gone without a shutdown (#420):
                // the GPU is failed, as `encode_chain` fails it on a send
                // the worker refuses, for callers that now never send.
                if std::thread::panicking() {
                    self.health.fail(WORKER_STOPPED);
                }
                slots.close(self.health.failure().unwrap_or(SHUT_DOWN));
            }
        }
    }

    /// The loop itself: serves requests until something ends it, and says
    /// why. The decisions are [`next_take`], [`next_begin`], [`admit`],
    /// [`HangRule::waited_out`], [`Misses::judge`] and [`LoopEnd::ending`],
    /// and what the upload slots say (`UploadSlots::lanes`: a demand tile
    /// coming, a queued prefetch request void); [`Serving`] acts on them.
    fn serve<P: PipelinedProcessor>(
        processor: &mut P,
        queues: &mut WorkerQueues,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        rule: HangRule,
        clock: &dyn Clock,
        load: &GpuUnitLoad,
    ) -> LoopEnd {
        let slot_lanes = processor.upload_slots().map(|slots| slots.lanes());
        Serving {
            processor,
            queues,
            shutdown,
            health,
            rule,
            clock,
            slot_lanes,
            misses: Misses::default(),
            begun: std::collections::VecDeque::new(),
            last_finished: None,
            lanes: Vec::new(),
            load,
            backlogged: false,
            idle: false,
        }
        .run()
    }

    /// Whether a tile the worker takes gives a sample of `H` (#475), the
    /// caller's time from its upload slot granted to its request taken: the
    /// write of level 0 and the hand-off, and nothing else. The one place
    /// this is decided.
    ///
    /// - A demand tile only: a prefetch tile may be held for demand or
    ///   yield its slot, and either would put the length of a demand burst
    ///   into `H`.
    /// - With a slot it did not wait for (`slot_waited` is `Some(false)`):
    ///   its queue wait runs from its claim, which is then the instant of
    ///   the grant. A tile that waited in the slot queue, or one without a
    ///   slot (the worker writes level 0), gives none.
    /// - Taken by a worker it found idle (`while_idle`): a request that
    ///   waited in the channel behind a tile in flight waited for that tile
    ///   too, which the estimate already counts as a tile ahead (`P`).
    pub(super) fn samples_handoff(
        lane: GpuLane,
        slot_waited: Option<bool>,
        while_idle: bool,
    ) -> bool {
        lane == GpuLane::Demand && slot_waited == Some(false) && while_idle
    }

    /// What a finished tile gives the unit's load (#475), by
    /// [`finish_samples`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct FinishSamples {
        /// Its time, by lane.
        pub tile: bool,
        /// Its time as a sample of `L`.
        pub latency: bool,
        /// A sample of `P`: the time since the previous finish.
        pub period: Option<Duration>,
    }

    impl FinishSamples {
        /// Nothing: what a failed tile gives.
        pub(super) const NONE: Self = Self {
            tile: false,
            latency: false,
            period: None,
        };
    }

    /// What a tile finished at `finished_at` gives the unit's load (#475),
    /// the one place this is decided: nothing when it failed (`ok` false);
    /// else its time, by lane; `L` when it was begun with nothing in
    /// flight (not `overlapped`); and `P`, the time since the `previous`
    /// finish, when the worker had more work then (`backlogged`).
    pub(super) fn finish_samples(
        ok: bool,
        overlapped: bool,
        backlogged: bool,
        previous: Option<Instant>,
        finished_at: Instant,
    ) -> FinishSamples {
        if !ok {
            return FinishSamples::NONE;
        }
        FinishSamples {
            tile: true,
            latency: !overlapped,
            period: previous
                .filter(|_| backlogged)
                .map(|previous| finished_at.saturating_duration_since(previous)),
        }
    }

    /// Whether the worker has more work after a finish (#475), so that the
    /// next finish is a period sample: the tile succeeded (`ok`), and a
    /// tile is still begun (`begun_left`) or either lane holds a request.
    pub(super) fn still_backlogged(
        ok: bool,
        begun_left: usize,
        demand: QueueState,
        prefetch: QueueState,
    ) -> bool {
        ok && (begun_left > 0 || demand == QueueState::Ready || prefetch == QueueState::Ready)
    }

    /// A request the worker took and admitted, its upload slot secured: to
    /// be begun.
    struct Admitted {
        /// The request, its slot and its reservation taken out.
        request: GpuEncodeRequest,
        slot: Option<SlotClaim>,
        reservation: Option<Reservation>,
        /// When the worker took it.
        taken: Instant,
        queue_wait: Duration,
    }

    /// A tile the worker began and has not finished (#425).
    struct Begun<T> {
        lane: GpuLane,
        /// When the worker took it: `process` runs from here, and so does
        /// its deadline unless a tile ahead of it finishes later
        /// ([`judged_from`]).
        taken: Instant,
        /// Kept until the finish, for a hand-back if the tile is never
        /// finished.
        image: RgbaImage,
        output: Vec<u8>,
        response: oneshot::Sender<GpuEncodeReply>,
        timing: GpuTileTiming,
        /// The processor's handle, or the error its `begin` returned: the
        /// tile's result, given when its turn to finish comes, so tiles are
        /// judged in the order they were taken.
        tile: Result<T, DdsError>,
        span: tracing::Span,
    }

    /// The loop's state: the tiles begun and not finished, oldest first,
    /// the misses in a row, and when the last tile finished.
    struct Serving<'a, P: PipelinedProcessor> {
        processor: &'a mut P,
        queues: &'a mut WorkerQueues,
        shutdown: &'a CancellationToken,
        health: &'a SharedGpuHealth,
        rule: HangRule,
        clock: &'a dyn Clock,
        /// What the processor's upload slots publish for the worker (#486):
        /// whether a demand tile is coming, and whether a queued prefetch
        /// request's claim is void. `None` for a processor without slots,
        /// whose worker holds no prefetch request back.
        slot_lanes: Option<watch::Receiver<LaneState>>,
        misses: Misses,
        begun: std::collections::VecDeque<Begun<P::InFlight>>,
        /// When the worker last finished a tile: the next tile is judged
        /// from here at the earliest ([`judged_from`]).
        last_finished: Option<Instant>,
        /// The lanes of `begun`, oldest first, for `next_begin`: kept so
        /// the begin loop does not allocate on every pass.
        lanes: Vec<GpuLane>,
        /// The unit's load, published as tiles begin and finish (#475).
        load: &'a GpuUnitLoad,
        /// Whether, at the last finish, the worker had more work: the next
        /// finish is then a period sample (`P`). Cleared when the worker
        /// goes idle: work that never started (its caller left, its job was
        /// cancelled, the valve handed it back) is no backlog.
        backlogged: bool,
        /// Whether the worker has found nothing to do since it last began a
        /// tile: a request it takes then reached an idle worker, whether it
        /// woke the worker or arrived while the worker, woken by the slots,
        /// was looking again. A sample of `H` needs that
        /// ([`samples_handoff`]).
        idle: bool,
    }

    impl<P: PipelinedProcessor> Serving<'_, P> {
        /// What the upload slots say now (#486): while a demand tile is
        /// coming no prefetch tile is begun, and a void prefetch request is
        /// taken at once. Marks the answer as seen, so the idle wait that
        /// follows wakes on the next change, and a change between this
        /// look and that wait is not lost.
        fn look(&mut self) -> LaneState {
            self.slot_lanes
                .as_mut()
                .map(|lanes| *lanes.borrow_and_update())
                .unwrap_or_default()
        }

        fn run(mut self) -> LoopEnd {
            loop {
                if self.begun.is_empty() {
                    // Found stuck (#529): its callers have left, and the
                    // device may never finish its work, whatever else
                    // ended the loop meanwhile.
                    if self.health.is_stuck() {
                        // The reason may not be visible yet: stuck is
                        // marked before the health fails.
                        hand_back_all(self.queues, self.health.failure().unwrap_or("GPU stuck"));
                        return LoopEnd::Stuck;
                    }
                    if self.shutdown.is_cancelled() {
                        tracing::info!("GPU pipeline worker: shutdown signal received");
                        fail_queue_at_shutdown(self.queues);
                        return LoopEnd::ShutDown;
                    }
                    // Failed from outside the loop: the device was lost.
                    if let Some(reason) = self.health.failure() {
                        hand_back_all(self.queues, reason);
                        return LoopEnd::DeviceLost;
                    }
                    let look = self.look();
                    if self.take_void(look) {
                        continue;
                    }
                    let (lane, request) = match self.queues.take(look.demand_coming) {
                        Taken::Request(lane, request) => (lane, request),
                        Taken::Empty => {
                            // An idle worker has no backlog, a prefetch
                            // request held for demand included: the wait
                            // below must not end up in a period (#475).
                            self.backlogged = false;
                            self.idle = true;
                            // Tests only: the signal that the clear above
                            // has run, for tests that must act after it.
                            #[cfg(test)]
                            self.load.idles.fetch_add(1, Ordering::SeqCst);
                            match wait_for_work(
                                self.queues,
                                self.shutdown,
                                self.health,
                                &mut self.slot_lanes,
                                look,
                            ) {
                                // The void request, which was still on its
                                // way to the channel at the look.
                                Woken::Request(GpuLane::Prefetch, request)
                                    if look.prefetch_void =>
                                {
                                    self.send_back(request);
                                    continue;
                                }
                                Woken::Request(lane, request) => (lane, request),
                                // A shutdown, a failure, a lane closed or
                                // a change in what the slots say: the
                                // checks above and `take` see which.
                                Woken::Signal => continue,
                            }
                        }
                        Taken::Closed => return LoopEnd::Closed,
                    };
                    // Found queued after a tile, or reaching an idle worker.
                    let while_idle = self.idle;
                    if let Err(end) = self.start(lane, request, while_idle) {
                        return end;
                    }
                    continue;
                }

                // Tiles are begun, and the GPU was failed from outside the
                // loop: the device was lost. The tiles not yet finishing go
                // back to their callers, images and all, as the queue does
                // once nothing is begun (the check above), rather than be
                // finished on a dead device.
                if let Some(reason) = self.health.failure() {
                    let reason = reason.to_string();
                    self.abandon_begun(&reason, |_| true);
                    continue;
                }

                // Begin the next tile now while the rule allows (#425),
                // never after a shutdown.
                while !self.shutdown.is_cancelled() {
                    self.lanes.clear();
                    self.lanes.extend(self.begun.iter().map(|b| b.lane));
                    let look = self.look();
                    if self.take_void(look) {
                        continue;
                    }
                    let Some(lane) = next_begin(
                        P::DEPTH,
                        &self.lanes,
                        state(&self.queues.demand),
                        state(&self.queues.prefetch),
                        look.demand_coming,
                    ) else {
                        break;
                    };
                    // The one reader: a buffered request is still there.
                    let Ok(request) = self.queues.lane(lane).try_recv() else {
                        break;
                    };
                    if let Err(end) = self.start(lane, request, false) {
                        return end;
                    }
                }

                if let Err(end) = self.finish_oldest() {
                    return end;
                }
            }
        }

        /// Admits a request the worker took ([`admitted`](Self::admitted))
        /// and, if it starts, begins it. `while_idle`: the request reached
        /// an idle worker, so its wait was its caller's hand-off alone, a
        /// sample of `H` when the tile gives one ([`samples_handoff`]).
        /// `Err` ends the loop: the processor panicked.
        fn start(
            &mut self,
            lane: GpuLane,
            request: GpuEncodeRequest,
            while_idle: bool,
        ) -> Result<(), LoopEnd> {
            let Some(tile) = self.admitted(lane, request) else {
                return Ok(());
            };
            let slot_waited = tile.slot.as_ref().map(SlotClaim::waited);
            if samples_handoff(lane, slot_waited, while_idle) {
                self.load.record_handoff(tile.queue_wait);
            }
            // Busy from here: a request found queued after this tile
            // waited for it.
            self.idle = false;
            self.begin(lane, tile)
        }

        /// Takes the queued prefetch request whose claim is void (#486),
        /// when `look` says there is one and it has arrived: its slot went
        /// to a demand tile, or its caller left. Whether one was taken.
        ///
        /// The request is never begun, so it is taken whatever the worker
        /// holds back and however many tiles are in flight: a tile that
        /// yielded goes back to its caller to claim again, and a request
        /// its caller left is dropped with its image and its place.
        fn take_void(&mut self, look: LaneState) -> bool {
            if !look.prefetch_void {
                return false;
            }
            // The one reader, and no prefetch claim is granted while a void
            // one is queued: the request at the front is the void one.
            let Ok(request) = self.queues.prefetch.try_recv() else {
                return false;
            };
            self.send_back(request);
            true
        }

        /// Answers a prefetch request taken as void, without beginning it.
        fn send_back(&mut self, request: GpuEncodeRequest) {
            let Some(live) = self.admitted(GpuLane::Prefetch, request) else {
                return;
            };
            // Never: the slots say void only while the one claim queued on
            // the prefetch lane is void. Were it not, the tile may not be
            // begun here (a demand tile may be coming, another prefetch
            // tile in flight): its image is the CPU's rather than lost.
            debug_assert!(false, "a prefetch request taken as void holds its slot");
            let Admitted {
                request,
                slot,
                reservation,
                ..
            } = live;
            drop(reservation);
            drop(slot);
            hand_back(request, "taken as a void request while it held its slot");
        }

        /// Admits a request the worker took ([`admit`]) and secures its
        /// upload slot. `None`: the request is answered, or dropped, and
        /// not begun.
        fn admitted(&mut self, lane: GpuLane, mut request: GpuEncodeRequest) -> Option<Admitted> {
            // The tile counts as waiting until it is in flight (#475).
            let reservation = request.reservation.take();
            let slot = request.slot.take();
            debug_assert!(
                reservation.as_ref().is_none_or(|r| r.lane() == lane),
                "a request reserved for one lane was sent on the other's channel"
            );
            let taken = self.clock.now();
            let queue_wait = taken.saturating_duration_since(request.sent_at);
            match admit(
                lane,
                request.cancel.is_cancelled(),
                queue_wait,
                &self.rule,
                &request.claim,
            ) {
                Admission::Start => {}
                // A cancelled job's tile is not paid for yet: skipped, not
                // encoded (#422).
                Admission::Skip => {
                    drop(reservation);
                    drop(slot);
                    tracing::debug!(
                        lane = lane.name(),
                        "GPU worker skipped a tile whose job was cancelled"
                    );
                    let _ = request.response.send(GpuEncodeReply::Cancelled);
                    return None;
                }
                Admission::CallerLeft => {
                    drop(reservation);
                    drop(slot);
                    tracing::debug!(
                        lane = lane.name(),
                        "GPU worker skipped a tile whose caller left"
                    );
                    return None;
                }
                // The valve exists for the FUSE timeout: a prefetch request
                // has no deadline and waits for the GPU (#421). Not a miss:
                // the GPU never saw it.
                Admission::HandBack => {
                    drop(reservation);
                    drop(slot);
                    let waited_ms = queue_wait.as_millis() as u64;
                    tracing::debug!(
                        waited_ms,
                        "GPU worker handed back a tile that waited too long"
                    );
                    hand_back(
                        request,
                        &format!(
                            "waited {waited_ms} ms in the queue, past the GPU's {} ms deadline",
                            self.rule.deadline.as_millis()
                        ),
                    );
                    return None;
                }
            }

            // The slot is the worker's from here: no demand caller can take
            // it any more (#486). One that already did leaves the tile
            // without a slot: not begun, and sent back with its image and
            // its place among the unit's waiting tiles, to claim again.
            let slot = match slot.map(SlotClaim::secure).transpose() {
                Ok(slot) => slot,
                Err(Yielded) => {
                    tracing::debug!(
                        lane = lane.name(),
                        "GPU worker sent back a tile whose upload slot went to a demand tile"
                    );
                    let _ = request.response.send(GpuEncodeReply::Yielded(YieldedTile {
                        image: request.image,
                        output: request.output,
                        reservation,
                    }));
                    return None;
                }
            };

            Some(Admitted {
                request,
                slot,
                reservation,
                taken,
                queue_wait,
            })
        }

        /// Begins an admitted tile. `Err` ends the loop: the processor
        /// panicked.
        fn begin(&mut self, lane: GpuLane, tile: Admitted) -> Result<(), LoopEnd> {
            let Admitted {
                request,
                slot,
                reservation,
                taken,
                queue_wait,
            } = tile;
            let GpuEncodeRequest {
                image,
                format,
                mipmap_count,
                sent_at: _,
                output,
                cancel: _,
                claim: _,
                reservation: _,
                slot: _,
                response,
            } = request;
            let mut timing = GpuTileTiming {
                queue_wait,
                overlapped: !self.begun.is_empty(),
                ..GpuTileTiming::default()
            };
            tracing::debug!(
                format = ?format,
                width = image.width(),
                height = image.height(),
                mipmap_count,
                lane = lane.name(),
                in_flight = self.begun.len(),
                "GPU pipeline: processing full tile"
            );
            let span = tracing::debug_span!(
                target: "profiling",
                "gpu_tile",
                width = image.width(),
                height = image.height(),
                levels = mipmap_count,
                lane = lane.name(),
                gpu_mips_us = tracing::field::Empty,
                gpu_kernel_us = tracing::field::Empty,
            );
            // The bound on the begin itself. Its finish gets the deadline
            // that runs from when it becomes the oldest tile
            // (`finish_oldest`).
            let begin_deadline = taken + self.rule.deadline;
            // In flight from here, its begin included: a begin that never
            // returns is a stuck GPU too (#529).
            self.load.set_in_flight(self.begun.len() + 1, taken);
            // The chain is written into the caller's file, after its
            // header, in place (#423).
            let payload_len = output.len().checked_sub(layout::HEADER_LEN);
            let processor = &mut *self.processor;
            let begun = span.in_scope(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let payload_len = payload_len.ok_or_else(|| {
                        DdsError::CompressionFailed(
                            "the DDS file is shorter than its header".to_string(),
                        )
                    })?;
                    match slot {
                        Some(slot) => processor.begin_written(
                            slot,
                            &image,
                            format,
                            mipmap_count,
                            payload_len,
                            begin_deadline,
                            &mut timing,
                        ),
                        None => processor.begin(
                            &image,
                            format,
                            mipmap_count,
                            payload_len,
                            begin_deadline,
                            &mut timing,
                        ),
                    }
                }))
            });
            let tile = match begun {
                Ok(tile) => tile,
                Err(panic_info) => {
                    timing.process = self.clock.now().saturating_duration_since(taken);
                    // Counted out before the caller is answered (#475).
                    drop(reservation);
                    return Err(self.panicked(panic_info.as_ref(), response, timing));
                }
            };
            self.begun.push_back(Begun {
                lane,
                taken,
                image,
                output,
                response,
                timing,
                tile,
                span,
            });
            self.load.set_in_flight(self.begun.len(), taken);
            // In flight now, so no longer waiting (#475).
            drop(reservation);
            Ok(())
        }

        /// Finishes the oldest begun tile, judges it and answers it. `Err`
        /// ends the loop: the processor panicked, or the misses failed the
        /// GPU.
        fn finish_oldest(&mut self) -> Result<(), LoopEnd> {
            let Some(Begun {
                lane,
                taken,
                image,
                mut output,
                response,
                mut timing,
                tile,
                span,
            }) = self.begun.pop_front()
            else {
                return Ok(());
            };
            // The tile is the oldest now: its time runs from here, never
            // from behind the tile ahead of it (#425).
            let from = judged_from(taken, self.last_finished);
            let deadline = from + self.rule.deadline;
            let processor = &mut *self.processor;
            let finished = span.in_scope(|| match tile {
                Err(error) => Ok(Err(error)),
                Ok(tile) => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let payload = &mut output[layout::HEADER_LEN..];
                    processor.finish(tile, image, deadline, &mut timing, payload)
                })),
            });
            let finished_at = self.clock.now();
            let previous_finish = self.last_finished.replace(finished_at);
            timing.process = finished_at.saturating_duration_since(taken);
            // What the tile is judged by: its own time as the oldest tile.
            let took = finished_at.saturating_duration_since(from);
            // The GPU's own time for the tile's compute passes, from
            // timestamp queries, where the device has them (#476, #424).
            if let Some(mips) = timing.gpu_mips {
                span.record("gpu_mips_us", mips.as_micros() as u64);
            }
            if let Some(kernel) = timing.gpu_kernel {
                span.record("gpu_kernel_us", kernel.as_micros() as u64);
            }
            drop(span);

            let result = match finished {
                Ok(result) => result.map(|()| output),
                Err(panic_info) => {
                    return Err(self.panicked(panic_info.as_ref(), response, timing))
                }
            };
            self.publish_finish(lane, &timing, result.is_ok(), finished_at, previous_finish);

            let error = result.as_ref().err().map(ToString::to_string);
            let verdict = self.misses.judge(self.rule, took, error);
            let reply = GpuEncodeReply::Processed { result, timing };
            if verdict != Verdict::InTime {
                tracing::debug!(
                    misses = self.misses.count(),
                    ?verdict,
                    lane = lane.name(),
                    took_ms = took.as_millis() as u64,
                    process_ms = timing.process.as_millis() as u64,
                    "GPU tile missed its deadline or failed"
                );
            }
            // What the verdict asks, in order ([`finish_steps`]). The
            // reason a late tile's hand-backs carry, until the health's
            // failure replaces it.
            let mut reason = std::borrow::Cow::Borrowed(MISSED_AHEAD);
            let mut answer = Some((response, reply));
            for step in finish_steps(&verdict) {
                match step {
                    FinishStep::FailHealth => {
                        if let Verdict::Failed { reason: why, .. } = &verdict {
                            self.health.fail(why.clone());
                        }
                        reason = self.health.failure().unwrap_or_default().to_string().into();
                    }
                    FinishStep::AbandonBegun(BegunLanes::WithDeadline) => {
                        self.abandon_begun(&reason, GpuLane::has_deadline);
                    }
                    FinishStep::AbandonBegun(BegunLanes::All) => {
                        self.abandon_begun(&reason, |_| true);
                    }
                    FinishStep::HandBackQueued(lane) => {
                        hand_back_queued(self.queues.lane(lane), &reason);
                    }
                    FinishStep::HandBackAll => hand_back_all(self.queues, &reason),
                    FinishStep::Answer => {
                        if let Some((response, reply)) = answer.take() {
                            let _ = response.send(reply);
                        }
                    }
                    FinishStep::End(end) => return Err(end),
                }
            }
            Ok(())
        }

        /// A finished tile, published to the unit's load (#475): tiles in
        /// flight; for a tile that succeeded, its time by lane, `L` when it
        /// was begun with nothing in flight, and `P` when the worker had more
        /// work at the previous finish.
        fn publish_finish(
            &mut self,
            lane: GpuLane,
            timing: &GpuTileTiming,
            ok: bool,
            finished_at: Instant,
            previous: Option<Instant>,
        ) {
            // The figures first, the tiles in flight after: a decision
            // that sees nothing in flight then reads this tile's `L`, not
            // the one before it.
            let samples = finish_samples(
                ok,
                timing.overlapped,
                self.backlogged,
                previous,
                finished_at,
            );
            if samples.tile {
                self.load.record_tile(lane, timing.process);
            }
            if samples.latency {
                self.load.latency.record(timing.process);
            }
            if let Some(period) = samples.period {
                self.load.period.record(period);
            }
            self.load.set_in_flight(self.begun.len(), finished_at);
            self.backlogged = still_backlogged(
                ok,
                self.begun.len(),
                state(&self.queues.demand),
                state(&self.queues.prefetch),
            );
        }

        /// Abandons the begun tiles of the lanes `which` selects and hands
        /// their images back, oldest first; the others stay begun.
        fn abandon_begun(&mut self, reason: &str, which: impl Fn(GpuLane) -> bool) {
            let mut kept = std::collections::VecDeque::new();
            let mut handed = Vec::new();
            while let Some(begun) = self.begun.pop_front() {
                if which(begun.lane) {
                    handed.push(begun);
                } else {
                    kept.push_back(begun);
                }
            }
            self.begun = kept;
            // What remains in flight is published before any caller hears
            // its tile came back (#475).
            self.load.set_in_flight(self.begun.len(), self.clock.now());
            for begun in handed {
                if let Ok(tile) = begun.tile {
                    self.processor.abandon(tile);
                }
                tracing::debug!(
                    lane = begun.lane.name(),
                    reason,
                    "GPU worker handed back a begun tile"
                );
                let _ = begun.response.send(GpuEncodeReply::Returned {
                    image: begun.image,
                    reason: reason.to_string(),
                });
            }
        }

        /// The processor panicked in a tile's `begin` or `finish`: that tile
        /// fails with the panic's message, the GPU is failed, and every
        /// other begun tile and every queued request is handed back (#420).
        /// Nothing more is asked of the processor: after a panic nothing is
        /// known of it.
        fn panicked(
            &mut self,
            panic_info: &(dyn std::any::Any + Send),
            response: oneshot::Sender<GpuEncodeReply>,
            timing: GpuTileTiming,
        ) -> LoopEnd {
            let msg = crate::panic::panic_message(panic_info);
            let message = format!("GPU worker panicked: {msg}");
            self.health.fail(message.clone());
            let reason = self.health.failure().unwrap_or_default().to_string();
            // Nothing is in flight before any caller hears (#475).
            let handed = std::mem::take(&mut self.begun);
            self.load.set_in_flight(0, self.clock.now());
            // The image was inside the processor: this tile is lost.
            let _ = response.send(GpuEncodeReply::failed(message, timing));
            for begun in handed {
                let _ = begun.response.send(GpuEncodeReply::Returned {
                    image: begun.image,
                    reason: reason.clone(),
                });
            }
            hand_back_all(self.queues, &reason);
            LoopEnd::Panicked
        }
    }

    /// What woke an idle worker ([`wait_for_work`]).
    // Returned and matched at once, as `Taken` is.
    #[allow(clippy::large_enum_variant)]
    pub(super) enum Woken {
        /// A request, the first to reach either empty channel; on a tie,
        /// demand's.
        Request(GpuLane, GpuEncodeRequest),
        /// The shutdown, the GPU's failure, a lane's last sender gone, or a
        /// change in what the upload slots say.
        Signal,
    }

    /// Blocks the idle worker until [`next_wake`] has something for it
    /// (#423): no polling, so an idle worker never wakes on its own, and a
    /// request reaching it is taken at once.
    ///
    /// tokio's channels, its `watch` and `CancellationToken` need no
    /// runtime to be awaited: the worker blocks on its own thread with
    /// `pollster`.
    pub(super) fn wait_for_work(
        queues: &mut WorkerQueues,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        slot_lanes: &mut Option<watch::Receiver<LaneState>>,
        look: LaneState,
    ) -> Woken {
        pollster::block_on(next_wake(queues, shutdown, health, slot_lanes, look))
    }

    /// Whether the idle worker reads the prefetch channel while it waits,
    /// given what the slots said at its `look` (#486). The one place this
    /// is decided, and it agrees with [`next_take`]:
    ///
    /// - not while a demand tile is coming: a prefetch request that
    ///   arrives is held, and stays queued;
    /// - unless the demand channel is closed, through which nothing can
    ///   come: then nothing is held;
    /// - and always for a void request, which is on its way to the channel
    ///   and is taken to be answered, not begun.
    pub(super) fn reads_prefetch(look: LaneState, demand_open: bool) -> bool {
        look.prefetch_void || !(look.demand_coming && demand_open)
    }

    /// What the idle worker waits for: a request it may take, the shutdown
    /// token cancelled, the GPU failed, a lane closed, or a change in what
    /// the upload slots say (#486). Awaited only when [`next_take`] found
    /// nothing to take, so the first request to arrive is the one it would
    /// take; demand wins a tie (`biased`).
    ///
    /// `look` is what the worker just read from `slot_lanes`
    /// (`Serving::look`, which marked it seen). While a demand tile is
    /// coming the prefetch channel is not read ([`reads_prefetch`]): a
    /// prefetch request there, or one that arrives meanwhile, is held and
    /// stays queued. The worker is then woken by the demand request, or by
    /// the change when the demand tile stops coming without one (its claim
    /// dropped, its caller gone, the slots closed) or when the held
    /// request's claim becomes void (its slot taken by a demand caller, its
    /// own caller gone), and the loop looks again. A change that came after
    /// the worker's read and before this wait is seen here at once: the
    /// receiver remembers what was read, so no wake-up is lost. With no
    /// demand tile coming a change wakes the worker too, so a prefetch
    /// request is not taken on an answer that is already stale.
    ///
    /// Returns at once when both channels are closed: the last senders
    /// may go between the worker's look at the queues and this wait, and
    /// with neither channel left to wait on, only a shutdown or a failure
    /// would wake it, so the loop would never see that every sender is
    /// gone.
    pub(super) async fn next_wake(
        queues: &mut WorkerQueues,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        slot_lanes: &mut Option<watch::Receiver<LaneState>>,
        look: LaneState,
    ) -> Woken {
        let demand_open = state(&queues.demand) != QueueState::Closed;
        let prefetch_open = state(&queues.prefetch) != QueueState::Closed;
        if !demand_open && !prefetch_open {
            // `take` sees both closed and the loop ends.
            return Woken::Signal;
        }
        let read_prefetch = prefetch_open && reads_prefetch(look, demand_open);
        let WorkerQueues { demand, prefetch } = queues;
        let woken = |lane, request: Option<GpuEncodeRequest>| {
            request.map_or(Woken::Signal, |request| Woken::Request(lane, request))
        };
        // Whether the slots are still there to change their answer.
        let change = async {
            match slot_lanes.as_mut() {
                Some(lanes) => lanes.changed().await.is_ok(),
                None => std::future::pending().await,
            }
        };
        // `None`: the slots were dropped.
        let woke = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Some(Woken::Signal),
            _ = health.failed() => Some(Woken::Signal),
            alive = change => alive.then_some(Woken::Signal),
            request = demand.recv(), if demand_open => Some(woken(GpuLane::Demand, request)),
            request = prefetch.recv(), if read_prefetch => {
                Some(woken(GpuLane::Prefetch, request))
            }
        };
        woke.unwrap_or_else(|| {
            // Nothing comes through slots that are gone, and a receiver
            // that only errs must not be waited on again: it would wake
            // the worker in a loop.
            *slot_lanes = None;
            Woken::Signal
        })
    }

    /// What one tile the processor returned from means for the GPU
    /// ([`Misses::judge`]).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum Verdict {
        /// Succeeded in time: answer it and carry on; the misses are
        /// cleared.
        InTime,
        /// A miss, not yet enough to fail the GPU. A `late` one hands back
        /// the requests queued behind it.
        Missed {
            /// Whether it ran late rather than failed in time.
            late: bool,
        },
        /// The last of [`HangRule::misses`] in a row: the GPU is failed
        /// with `reason` and the loop ends ([`LoopEnd::Missed`]).
        Failed {
            /// The health's reason.
            reason: String,
            /// Whether any of the misses ran late.
            hung: bool,
        },
    }

    /// Why a tile behind a late one is handed back (#421, #425).
    const MISSED_AHEAD: &str = "a GPU tile ahead of it missed its deadline";

    /// Which begun tiles a [`FinishStep::AbandonBegun`] hands back.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BegunLanes {
        /// Those of the lanes with a deadline ([`GpuLane::has_deadline`]).
        WithDeadline,
        /// Every one.
        All,
    }

    /// One thing the worker does once a tile is judged, in the order
    /// [`finish_steps`] gives.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum FinishStep {
        /// Fail the GPU with the verdict's reason; the hand-backs after it
        /// carry the health's failure.
        FailHealth,
        /// Hand back the begun tiles of these lanes, oldest first.
        AbandonBegun(BegunLanes),
        /// Hand back the requests queued in this lane now.
        HandBackQueued(GpuLane),
        /// Close both lanes and hand back every request in either.
        HandBackAll,
        /// Answer the tile.
        Answer,
        /// End the loop.
        End(LoopEnd),
    }

    /// What the worker does with a judged tile, in order: the one place
    /// this is decided. On a miss the queue is handed back before the tile
    /// is answered, so it is the queue that waited behind that tile, never
    /// a request its caller sent after the reply (pinned in the default
    /// suite by `a_late_tile_hands_the_queue_back_before_it_is_answered`,
    /// and on a spawned worker by the system test
    /// `tests/gpu_hand_back_order.rs`).
    ///
    /// - In time, or a miss in time: the answer.
    /// - A late miss: the tiles behind it go to the CPU now rather than
    ///   wait for the next one, on the lanes that have a deadline (prefetch
    ///   waits, #421), a tile already begun behind it among them (#425).
    /// - The miss that fails the GPU: the health failed, everything begun
    ///   and queued handed back, the answer, and the loop's end.
    pub(super) fn finish_steps(verdict: &Verdict) -> Vec<FinishStep> {
        match verdict {
            Verdict::InTime | Verdict::Missed { late: false } => vec![FinishStep::Answer],
            Verdict::Missed { late: true } => {
                let mut steps = vec![FinishStep::AbandonBegun(BegunLanes::WithDeadline)];
                steps.extend(
                    GpuLane::ALL
                        .into_iter()
                        .filter(|lane| lane.has_deadline())
                        .map(FinishStep::HandBackQueued),
                );
                steps.push(FinishStep::Answer);
                steps
            }
            Verdict::Failed { hung, .. } => vec![
                FinishStep::FailHealth,
                FinishStep::AbandonBegun(BegunLanes::All),
                FinishStep::HandBackAll,
                FinishStep::Answer,
                FinishStep::End(LoopEnd::Missed { hung: *hung }),
            ],
        }
    }

    /// The worker's tiles in a row that missed: ended at or past the
    /// deadline, or failed in time. A tile that succeeds in time clears it.
    #[derive(Debug, Default)]
    pub(super) struct Misses {
        count: u32,
        /// How many of them failed in time, rather than ran late.
        failed: u32,
        /// The last in-time failure's error.
        last_error: Option<String>,
    }

    impl Misses {
        /// The misses in a row so far.
        pub(super) fn count(&self) -> u32 {
            self.count
        }

        /// Judges one tile by `rule`: its processor call took `took`, and
        /// failed with `error` if any. A late tile is a miss whatever its
        /// result (its error, if any, is the deadline's); a tile in time is a
        /// miss when it failed, and clears the misses when it succeeded.
        pub(super) fn judge(
            &mut self,
            rule: HangRule,
            took: Duration,
            error: Option<String>,
        ) -> Verdict {
            let late = rule.is_late(took);
            match (late, error) {
                (false, None) => {
                    *self = Self::default();
                    return Verdict::InTime;
                }
                (false, Some(error)) => {
                    self.failed += 1;
                    self.last_error = Some(error);
                }
                (true, _) => {}
            }
            self.count += 1;
            if self.count >= rule.misses {
                Verdict::Failed {
                    reason: self.reason(rule.deadline),
                    hung: self.hung(),
                }
            } else {
                Verdict::Missed { late }
            }
        }

        /// Whether any of them ran late: the GPU may have stopped making
        /// progress, not just refused the work.
        fn hung(&self) -> bool {
            self.count > self.failed
        }

        /// The health's reason when these misses fail the GPU.
        fn reason(&self, deadline: Duration) -> String {
            let n = self.count;
            let ms = deadline.as_millis();
            match &self.last_error {
                None => format!("{n} tiles in a row missed the GPU's {ms} ms deadline"),
                Some(e) if self.failed == n => {
                    format!("{n} tiles in a row failed on the GPU, the last with: {e}")
                }
                Some(e) => format!(
                    "{n} tiles in a row failed on the GPU or missed its {ms} ms deadline, \
                     the last failure: {e}"
                ),
            }
        }
    }

    /// Answers `request` with its own image, untouched; its places go
    /// before its caller hears (#475).
    fn hand_back(mut request: GpuEncodeRequest, reason: &str) {
        request.release_places();
        let _ = request.response.send(GpuEncodeReply::Returned {
            image: request.image,
            reason: reason.to_string(),
        });
    }

    /// Hands back the requests buffered in the channel now, leaving it open.
    fn hand_back_queued(rx: &mut mpsc::Receiver<GpuEncodeRequest>, reason: &str) {
        let mut handed = 0;
        while let Ok(request) = rx.try_recv() {
            hand_back(request, reason);
            handed += 1;
        }
        if handed > 0 {
            tracing::debug!(handed, reason, "GPU worker handed queued tiles back");
        }
    }

    /// Closes both channels and hands back every request in either
    /// ([`WorkerQueues::drain`]), so no image is left behind with the
    /// receivers.
    ///
    /// Must be called off any runtime, on the worker's own thread.
    fn hand_back_all(queues: &mut WorkerQueues, reason: &str) {
        let handed = queues.drain(|request| hand_back(request, reason));
        tracing::debug!(handed, reason, "GPU worker handed its queue back");
    }

    /// Closes the channel and gives every request in it to `answer`, until
    /// no sender holds a slot (#464): the buffered requests, and those whose
    /// senders reserved a slot before the close and send after it.
    /// `blocking_recv` returns `None` only then, where `try_recv` reports
    /// the queue empty while a reserved slot is still to be filled, and a
    /// request sent into it after the loop ended would never be answered
    /// (`GpuEncoderChannel` keeps its sender for the session, so the reply
    /// channel is never dropped either). A send that comes after the close
    /// fails and returns the request to its caller with the error. Returns
    /// how many requests were answered.
    ///
    /// Must be called off any runtime, on the worker's own thread.
    fn drain(
        rx: &mut mpsc::Receiver<GpuEncodeRequest>,
        answer: &mut impl FnMut(GpuEncodeRequest),
    ) -> usize {
        rx.close();
        let mut answered = 0;
        while let Some(request) = rx.blocking_recv() {
            answer(request);
            answered += 1;
        }
        answered
    }

    /// The worker thread's end, for [`GpuWorkerHandle`] to wait on: set
    /// when the thread's closure returns or unwinds.
    #[derive(Default)]
    struct Ended {
        flag: std::sync::Mutex<bool>,
        changed: std::sync::Condvar,
        /// Cancelled with the flag, for an async wait.
        token: CancellationToken,
    }

    /// Marks [`Ended`] when dropped, on every way out of the thread.
    struct EndGuard(Arc<Ended>);

    impl Drop for EndGuard {
        fn drop(&mut self) {
            if let Ok(mut flag) = self.0.flag.lock() {
                *flag = true;
            }
            self.0.changed.notify_all();
            self.0.token.cancel();
        }
    }

    /// The GPU worker's thread, named [`WORKER_THREAD`], and its shutdown
    /// token (#423): the one handle the service keeps to stop the worker
    /// and wait for it, from async code ([`stop`](Self::stop)) or from a
    /// `Drop` ([`stop_blocking`](Self::stop_blocking)).
    ///
    /// A wait never outlasts its bound: a worker with tiles begun ends
    /// after them, each within its deadline ([`HangRule`]), but a driver call that
    /// never returns would hold its thread for good, and the handle then
    /// leaves it, as the process exit reclaims it.
    pub struct GpuWorkerHandle {
        thread: Option<std::thread::JoinHandle<()>>,
        ended: Arc<Ended>,
        shutdown: CancellationToken,
        /// The unit's watch thread (#529), for a unit's worker: never
        /// joined, it ends with the worker or once the GPU is stuck.
        watch: Option<std::thread::JoinHandle<()>>,
    }

    impl GpuWorkerHandle {
        /// Whether the worker's thread has ended.
        pub fn is_finished(&self) -> bool {
            self.ended.token.is_cancelled()
        }

        /// Tests only: whether the unit's watch thread has ended (#529),
        /// `true` for a worker without one.
        #[cfg(test)]
        pub(crate) fn watch_ended(&self) -> bool {
            self.watch
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished)
        }

        /// Waits up to `within` for the worker to end, and joins its thread:
        /// `None` if it is still running, else how the thread ended (the
        /// loop itself never panics).
        pub async fn wait(&mut self, within: Duration) -> Option<std::thread::Result<()>> {
            tokio::time::timeout(within, self.ended.token.cancelled())
                .await
                .ok()?;
            Some(self.join())
        }

        /// [`wait`](Self::wait), blocking the calling thread.
        pub fn wait_blocking(&mut self, within: Duration) -> Option<std::thread::Result<()>> {
            let flag = self.ended.flag.lock().ok()?;
            let (flag, _) = self
                .ended
                .changed
                .wait_timeout_while(flag, within, |ended| !*ended)
                .ok()?;
            let ended = *flag;
            drop(flag);
            ended.then(|| self.join())
        }

        /// Cancels the worker's shutdown token, then [`wait`](Self::wait)s:
        /// the worker finishes the tiles it has begun, fails every request
        /// queued in either lane (#464) and ends.
        pub async fn stop(&mut self, within: Duration) -> Option<std::thread::Result<()>> {
            self.shutdown.cancel();
            self.wait(within).await
        }

        /// [`stop`](Self::stop), blocking the calling thread.
        pub fn stop_blocking(&mut self, within: Duration) -> Option<std::thread::Result<()>> {
            self.shutdown.cancel();
            self.wait_blocking(within)
        }

        fn join(&mut self) -> std::thread::Result<()> {
            self.thread
                .take()
                .map_or(Ok(()), std::thread::JoinHandle::join)
        }
    }

    /// What a GPU unit's worker shares with the scheduler (#475).
    pub(super) struct UnitWorker {
        /// The unit's load: tiles waiting and in flight, `L`, `P`, busy time.
        pub load: Arc<GpuUnitLoad>,
        /// The unit's name in the log.
        pub device: String,
        /// The start trial to run before the first tile (#475), `None` for
        /// a worker that is ready at once; taken by the worker for the
        /// trial, so its tile is freed once the trial ends.
        pub trial: Option<StartTrial>,
    }

    impl UnitWorker {
        /// A worker no scheduler reads, with a load of its own: what
        /// [`spawn_tile_worker_with_clock`] gives the loop.
        pub(super) fn detached() -> Self {
            Self {
                load: Arc::new(GpuUnitLoad::new()),
                device: "GPU".to_string(),
                trial: None,
            }
        }
    }

    /// Spawn the worker loop around `processor` on a thread of its own,
    /// named [`WORKER_THREAD`] (#423): out of the runtime's blocking pool,
    /// where it would hold a thread for the session. It reads `queues`: a
    /// demand request whenever the worker is free, a prefetch request only
    /// while the demand channel is empty (#421), and blocks while both are
    /// empty, never polling. A single receiver is a demand channel with no
    /// prefetch ([`WorkerQueues`]'s `From`). Each request is answered with
    /// the processor's result, or with its own image
    /// ([`GpuEncodeReply::Returned`]) when the GPU does not take it. The
    /// loop ends:
    ///
    /// - when the shutdown token is cancelled, at once if idle, else
    ///   between tiles: the tiles begun are finished and answered; every
    ///   queued request of either lane, and every one whose sender already
    ///   holds a slot, fails with "GPU worker shut down" (#464);
    /// - when every sender of both channels is dropped, after the buffered
    ///   requests;
    /// - when the GPU fails (#420): the processor panics (the request whose
    ///   call panicked fails with the panic's message), `health` is failed
    ///   from outside (the device was lost), or `rule.misses` tiles in a row
    ///   end at or past `rule.deadline` or fail before it. `health` turns
    ///   Failed with the reason, and every tile begun and not finished and
    ///   every queued request of either lane is handed back;
    /// - when the unit's start trial fails (see [`UnitWorker::trial`]): it
    ///   runs before any request is taken, and a trial that panics, runs
    ///   late, has every kernel fail or times nothing fails the GPU, hands
    ///   the queue back and, after a panic or a late tile, leaves the
    ///   processor undropped; a shutdown during it fails the queue as
    ///   above.
    ///
    /// A processor of depth two ([`PipelinedProcessor::DEPTH`]) has the
    /// next tile begun while the one before is on the GPU, by
    /// `next_begin` (#425); one of depth one, every [`TileProcessor`],
    /// runs each tile start to end. Either way a tile's deadline runs from
    /// when it became the oldest tile in flight (`judged_from`): a tile is
    /// never charged for the one ahead of it.
    ///
    /// With upload slots (#486), no prefetch tile is begun while a demand
    /// tile is coming (its caller waits for a slot or holds one not yet
    /// begun): the request stays queued, and the worker is woken by the
    /// demand request or by a change in what the slots say (`next_wake`).
    /// A prefetch request whose claim is void (its slot went to a demand
    /// tile, or its caller left) is taken as soon as the worker is between
    /// tiles and answered [`GpuEncodeReply::Yielded`], or dropped: it is
    /// never begun.
    ///
    /// On the demand channel only (#421), a tile past its deadline that
    /// does not fail the GPU hands back the demand requests queued behind
    /// it, and a demand tile begun behind it, and a demand request taken after waiting past the deadline in the
    /// queue is handed back unprocessed ([`HangRule::waited_out`]). A
    /// prefetch request is processed however long it waited.
    ///
    /// When the loop ends, however, its upload slots (#486) close with the
    /// health's reason (the shutdown's when the health is not failed), so
    /// a caller waiting for a slot is answered; a worker that unwinds fails
    /// the health first. A demand caller whose turn for a slot comes after
    /// it waited past `rule.deadline` is handed back before it writes
    /// (`UploadSlots::judge_waits`).
    ///
    /// The processor is dropped when the loop ends, except after a GPU
    /// failed by a hang or a panic, when it is leaked so that its drop
    /// cannot pin the thread (see `run_worker_loop`).
    ///
    /// The loop reads the time on `clock`: it measures each request's queue
    /// wait from its `sent_at` and each tile's time on it, and gives the
    /// processor its deadline on it. The requests' senders must stamp
    /// `sent_at` on the same clock ([`GpuEncoderChannel::with_clock`]).
    ///
    /// The loop publishes its load to `unit` as it begins and finishes
    /// tiles (#475). With `unit.trial` the worker runs the start trial
    /// before it takes the first request (kernel kept, `L` and `P` seeded,
    /// unit marked ready); without one the unit is ready at once.
    ///
    /// # Errors
    ///
    /// The OS refused a thread.
    pub(super) fn try_spawn_unit_worker<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        rule: HangRule,
        clock: SharedClock,
        unit: UnitWorker,
    ) -> std::io::Result<GpuWorkerHandle> {
        let queues = queues.into();
        let ended = Arc::new(Ended::default());
        let guard = EndGuard(Arc::clone(&ended));
        let token = shutdown.clone();
        let thread = std::thread::Builder::new()
            .name(WORKER_THREAD.to_string())
            .spawn(move || {
                let _ended = guard;
                run_worker_loop(processor, queues, shutdown, health, rule, clock, unit);
            })?;
        Ok(GpuWorkerHandle {
            thread: Some(thread),
            ended,
            shutdown: token,
            watch: None,
        })
    }

    /// The worker loop around `processor` on [`SystemClock`], for a worker no
    /// scheduler reads ([`spawn_tile_worker_with_clock`]): tests only.
    #[cfg(test)]
    pub(super) fn spawn_tile_worker<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        rule: HangRule,
    ) -> GpuWorkerHandle {
        spawn_tile_worker_with_clock(
            processor,
            queues,
            shutdown,
            health,
            rule,
            Arc::new(SystemClock),
        )
    }

    /// The worker loop around `processor` on `clock`, on a thread of its
    /// own, for a worker no scheduler reads (a load of its own, no start
    /// trial): what the tests that drive the loop start, here and under
    /// `tests/`. A GPU unit's worker is started by [`start_gpu_unit`]. The
    /// loop is the one a unit runs (`try_spawn_unit_worker` says when it
    /// ends).
    ///
    /// # Panics
    ///
    /// The OS refused a thread.
    pub fn spawn_tile_worker_with_clock<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        rule: HangRule,
        clock: SharedClock,
    ) -> GpuWorkerHandle {
        try_spawn_unit_worker(
            processor,
            queues,
            shutdown,
            health,
            rule,
            clock,
            UnitWorker::detached(),
        )
        .expect("the OS starts the GPU worker's thread")
    }

    /// What one tick of a unit's watch did (#529), by [`watch_tick`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum WatchTick {
        /// The GPU is stuck, found now or before: the watch ends.
        Stop,
        /// Tiles are in flight: the unit's waiting callers were woken.
        WakeCallers,
        /// Nothing in flight: nobody was woken.
        Idle,
    }

    /// One tick of a unit's watch (#529): the stuck rule
    /// (`ScheduledGpu::fail_if_stuck`), and while tiles are in flight the
    /// callers waiting for the unit woken, to look again whether they wait
    /// behind a late tile ([`HangRule::behind_a_late_tile`]).
    pub(super) fn watch_tick(gpu: &ScheduledGpu) -> WatchTick {
        if gpu.fail_if_stuck() {
            return WatchTick::Stop;
        }
        if gpu.load.oldest_in_flight_since().is_some() {
            gpu.load.wake_watchers();
            return WatchTick::WakeCallers;
        }
        WatchTick::Idle
    }

    /// Starts a GPU unit's watch thread (#529), [`WATCH_THREAD`]: it applies
    /// the stuck rule (`ScheduledGpu::fail_if_stuck`) every [`WATCH_EVERY`],
    /// so a GPU stuck in a driver call is failed, and its waiting callers
    /// leave, whether or not a tile comes to trigger a decision; and while
    /// tiles are in flight it wakes the unit's waiting callers, so a demand
    /// tile behind a late one leaves at the deadline
    /// ([`HangRule::behind_a_late_tile`]). It ends once the GPU is stuck or
    /// the worker's thread has ended. A thread the OS refuses is logged:
    /// decisions and the dashboard still apply the stuck rule, and callers
    /// wait for the worker's valve.
    fn watch_unit(gpu: ScheduledGpu, ended: Arc<Ended>) -> Option<std::thread::JoinHandle<()>> {
        let watch = move || loop {
            if watch_tick(&gpu) == WatchTick::Stop {
                return;
            }
            let Ok(flag) = ended.flag.lock() else { return };
            match ended
                .changed
                .wait_timeout_while(flag, WATCH_EVERY, |ended| !*ended)
            {
                Ok((flag, _)) if !*flag => {}
                _ => return,
            }
        };
        match std::thread::Builder::new()
            .name(WATCH_THREAD.to_string())
            .spawn(watch)
        {
            Ok(thread) => Some(thread),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "GPU watch thread not started: a stuck GPU is found by decisions only"
                );
                None
            }
        }
    }

    /// A GPU unit (#475): its adapter, its worker's two channels and its
    /// load. Started by [`start_gpu_unit`]. The session's units are held by
    /// the unit registry (`dds::units::ComputeUnits`), in whose list a
    /// unit's place is its number, the scheduler's too: the unit carries
    /// none. The scheduler is given each unit's health and load only.
    pub struct GpuUnit {
        pub adapter: crate::system::GpuAdapter,
        pub channels: GpuEncoderChannels,
        pub load: Arc<GpuUnitLoad>,
    }

    impl GpuUnit {
        /// The channel of `lane`.
        pub fn channel(&self, lane: GpuLane) -> &GpuEncoderChannel {
            match lane {
                GpuLane::Demand => &self.channels.demand,
                GpuLane::Prefetch => &self.channels.prefetch,
            }
        }

        /// Its health, which both channels share with its worker (#420).
        pub fn health(&self) -> &SharedGpuHealth {
            self.channels.demand.health()
        }
    }

    /// What a GPU unit is started with (#475).
    pub struct UnitSpec {
        pub adapter: crate::system::GpuAdapter,
        /// Run before its first tile; `None`: ready at once.
        pub trial: Option<StartTrial>,
        pub rule: HangRule,
        /// The worker's and its channels' clock.
        pub clock: SharedClock,
    }

    impl UnitSpec {
        /// No trial, the default rule, the system clock.
        pub fn new(adapter: crate::system::GpuAdapter) -> Self {
            Self {
                adapter,
                trial: None,
                rule: HangRule::default(),
                clock: Arc::new(SystemClock),
            }
        }

        /// With a start trial before the first tile.
        pub fn with_trial(mut self, trial: StartTrial) -> Self {
            self.trial = Some(trial);
            self
        }

        /// On `clock`, the worker's and its channels'.
        pub fn with_clock(mut self, clock: SharedClock) -> Self {
            self.clock = clock;
            self
        }
    }

    /// Starts a GPU unit (#475): `processor`'s worker on two channels, both
    /// on the processor's upload slots (#486) and each holding one request
    /// per slot (a request is sent holding its slot, so a send never finds
    /// its channel full), with the unit's load published as tiles begin and
    /// finish and, when `spec.trial` is set, a start trial before the first
    /// tile. A processor without slots (the tests' processors) gets channels
    /// of [`CHANNEL_CAPACITY`], which its senders wait on.
    ///
    /// # Errors
    ///
    /// The OS refused a thread.
    pub fn start_gpu_unit<P: PipelinedProcessor + 'static>(
        processor: P,
        spec: UnitSpec,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
    ) -> std::io::Result<(GpuUnit, GpuWorkerHandle)> {
        // The stuck rule reads the worker's clock (#529).
        let load = Arc::new(GpuUnitLoad::with_clock({
            let clock = Arc::clone(&spec.clock);
            move || clock.now()
        }));
        let slots = processor.upload_slots();
        let capacity = channel_capacity(slots.as_ref().map(|slots| slots.count()));
        let (channels, queues) = gpu_lanes(capacity, capacity, health.clone(), shutdown.clone());
        let device = spec.adapter.short_name();
        channels.demand.stats().name_device(&device);
        channels.prefetch.stats().name_device(&device);
        let on = |channel: GpuEncoderChannel| {
            channel
                .with_clock(Arc::clone(&spec.clock))
                .with_upload_slots(slots.clone())
                .watched_by(Arc::clone(&load), spec.rule)
        };
        let channels = GpuEncoderChannels {
            demand: on(channels.demand),
            prefetch: on(channels.prefetch),
        };
        let watched = ScheduledGpu {
            health: health.clone(),
            load: Arc::clone(&load),
        };
        let mut worker = try_spawn_unit_worker(
            processor,
            queues,
            shutdown,
            health,
            spec.rule,
            Arc::clone(&spec.clock),
            UnitWorker {
                load: Arc::clone(&load),
                device,
                trial: spec.trial,
            },
        )?;
        worker.watch = watch_unit(watched, Arc::clone(&worker.ended));
        Ok((
            GpuUnit {
                adapter: spec.adapter,
                channels,
                load,
            },
            worker,
        ))
    }
}

pub use inner::*;

#[cfg(test)]
mod tests {
    use super::inner::{AfterTile, Ending, LoopEnd, Misses, Verdict};
    use super::*;
    use crate::dds::calibration::{StartTrial, TrialTile};
    use crate::dds::compressor::tests::varied;
    use crate::dds::compute::{GpuUnitLoad, Reservation};
    use crate::dds::gpu_adapter::SuiteGpu;
    use crate::dds::gpu_bc1::{Bc1Encoder, Bc1Kernel};
    use crate::dds::gpu_health::{device_lost, GpuHealth, SharedGpuHealth};
    use crate::dds::gpu_stats::GpuEncodeStats;
    use crate::dds::gpu_unit::start_unit;
    use crate::dds::gpu_upload::test_slots::{Level0, SlottedProcessor, Step};
    use crate::dds::gpu_upload::LaneState;
    use crate::dds::layout;
    use crate::dds::{
        DdsEncoder, DdsError, DdsFormat, IspcCompressor, MipmapStream, SoftwareCompressor,
    };
    use image::RgbaImage;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::sync::CancellationToken;

    // =========================================================================
    // Time in these tests
    // =========================================================================
    //
    // No test here passes or fails on how fast the machine runs. The rules
    // (`HangRule`, `Misses`, `LoopEnd`) are tested with plain durations. The
    // loop tests run the real loop on a `FakeClock` that moves only when a
    // fake processor (or the test) advances it, so a tile is late, or a
    // request waited out, because the test said so. Real time appears only
    // in the system tests, which run the loop on its own thread, as generous
    // failure guards (`GUARD`: `reply_of`, `loop_ends`, `waits_for`). The
    // unit tests drive the loop on the test's thread and poll the channel
    // with `now_or_never`: nothing there waits.

    /// The production rule: its numbers no longer matter to a test, since
    /// the clock is fake.
    const RULE: HangRule = HangRule {
        deadline: TILE_DEADLINE,
        misses: MISSES_BEFORE_FAILED,
    };
    /// A tile's time just past the deadline: late.
    const LATE: Duration = TILE_DEADLINE.saturating_add(Duration::from_millis(1));
    /// A tile's time just inside the deadline: in time.
    const IN_TIME: Duration = TILE_DEADLINE.saturating_sub(Duration::from_millis(1));

    fn test_adapter() -> crate::system::GpuAdapter {
        crate::system::GpuAdapter {
            name: "Test GPU".to_string(),
            kind: crate::system::GpuKind::Integrated,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    /// The join of a tile's end on a GPU's channel with its routing record,
    /// stated once: encoded is the GPU's tile, moved at the send is
    /// `CpuSooner` (the lane's `rerouted`), handed back is `CpuFallback`
    /// (its `fallback`), and a cancelled tile has no record. Catches: a
    /// hand-back recorded as a reroute, or a cancel recorded as a tile.
    #[test]
    fn a_tile_is_recorded_by_how_its_channel_ended_it() {
        use crate::dds::compute::Outcome;
        let image = || image::RgbaImage::new(4, 4);
        for (end, record) in [
            (TileEnd::Encoded(vec![0; 8]), Some(Outcome::Gpu)),
            (
                TileEnd::Cpu {
                    image: image(),
                    why: CpuWhy::Sooner,
                },
                Some(Outcome::CpuSooner),
            ),
            (
                TileEnd::Cpu {
                    image: image(),
                    why: CpuWhy::HandedBack("the GPU failed".to_string()),
                },
                Some(Outcome::CpuFallback),
            ),
            (
                TileEnd::Rebuild {
                    why: "the GPU failed the tile".to_string(),
                },
                Some(Outcome::CpuFallback),
            ),
            (TileEnd::Cancelled, None),
            (
                TileEnd::CancelledAfterStart {
                    why: "the GPU is stuck".to_string(),
                },
                None,
            ),
        ] {
            assert_eq!(end.outcome(), record, "{end:?}");
        }
    }

    /// A unit's channels hold one request per upload slot, whatever the
    /// compressor: a request is sent holding its slot, so no send can find
    /// its channel full. Catches: a capacity set by a policy again.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_units_channels_hold_one_request_per_upload_slot() {
        let processor = SlottedProcessor::new();
        let slots = processor.upload_slots().expect("slotted").count();
        assert_eq!(slots, 2);
        let (unit, mut worker) = start_gpu_unit(
            processor,
            UnitSpec::new(test_adapter()),
            CancellationToken::new(),
            SharedGpuHealth::new(),
        )
        .unwrap();
        for lane in GpuLane::ALL {
            assert_eq!(unit.channel(lane).capacity(), slots, "{lane:?}");
        }
        worker.stop(GUARD).await.expect("ended").unwrap();
    }

    /// A unit whose processor has no upload slots keeps the capacity of a
    /// channel that is its tiles' only bound.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_unit_without_slots_keeps_the_waiting_channels_capacity() {
        let (unit, mut worker) = start_gpu_unit(
            SoftwareProcessor,
            UnitSpec::new(test_adapter()),
            CancellationToken::new(),
            SharedGpuHealth::new(),
        )
        .unwrap();
        for lane in GpuLane::ALL {
            assert_eq!(unit.channel(lane).capacity(), CHANNEL_CAPACITY, "{lane:?}");
        }
        worker.stop(GUARD).await.expect("ended").unwrap();
    }

    /// A request without an upload slot waits for room in its channel, on
    /// either lane: nothing else bounds it. Catches: such a tile handed
    /// back, or sent past the capacity.
    #[tokio::test]
    async fn a_request_without_a_slot_waits_for_room_in_its_channel() {
        let (channels, mut queues) =
            gpu_lanes(1, 1, SharedGpuHealth::new(), CancellationToken::new());
        assert_eq!(queues.demand.max_capacity(), 1);
        assert_eq!(queues.prefetch.max_capacity(), 1);
        for lane in GpuLane::ALL {
            let channel = match lane {
                GpuLane::Demand => &channels.demand,
                GpuLane::Prefetch => &channels.prefetch,
            };
            let mut first = submit(channel, 4);
            assert!(futures::poll!(&mut first).is_pending());
            let mut second = submit(channel, 8);
            assert!(
                futures::poll!(&mut second).is_pending(),
                "{lane:?}: waits, not handed back"
            );
            let rx = match lane {
                GpuLane::Demand => &mut queues.demand,
                GpuLane::Prefetch => &mut queues.prefetch,
            };
            assert_eq!(rx.try_recv().unwrap().image.width(), 4);
            assert!(rx.try_recv().is_err(), "{lane:?}: the second is not sent");
            assert!(futures::poll!(&mut second).is_pending());
            assert_eq!(rx.try_recv().unwrap().image.width(), 8);
        }
    }

    /// A unit is a worker on its two channels, its health shared, its load
    /// published, and its processor's slots on both channels.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_started_unit_serves_its_channels_and_publishes_its_load() {
        // Never the system clock: on a loaded machine a tile could wait past
        // the deadline in real time and be handed back (#539). Each tile
        // takes 1 ms on this one, so that it has a latency to publish.
        let clock = FakeClock::new();
        let advance = clock.clone();
        let processor =
            SlottedProcessor::new().on_finish(move || advance.advance(Duration::from_millis(1)));
        let seen = processor.seen();
        let adapter = test_adapter();
        let health = SharedGpuHealth::new();
        let spec = UnitSpec::new(adapter.clone()).with_clock(clock.shared());
        let (unit, worker) =
            start_gpu_unit(processor, spec, CancellationToken::new(), health.clone()).unwrap();
        assert_eq!(&unit.adapter, &adapter);
        waits_for("the unit is ready", || unit.load.is_ready()).await;
        for lane in GpuLane::ALL {
            let channel = unit.channel(lane);
            let slot = claimed(channel).await;
            let image = varied(8, 4);
            slot.write(&image).unwrap();
            let outcome = channel
                .submit_tile(
                    image,
                    DdsFormat::BC1,
                    1,
                    file(8, 4, 1),
                    CancellationToken::new(),
                    with_slot(slot),
                )
                .await
                .map(answered)
                .unwrap();
            assert!(matches!(outcome, TileEnd::Encoded(_)), "{lane:?}");
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(unit.load.latency.get().is_some());
        health.fail("test");
        assert!(unit.health().is_failed());
        drop(unit);
        let mut worker = worker;
        worker.wait(GUARD).await.expect("ended").unwrap();
    }

    /// A clock that moves only when advanced. Clones share the time, so the
    /// test, its processors and the channel see one clock.
    #[derive(Clone)]
    struct FakeClock {
        base: Instant,
        offset_ns: Arc<AtomicU64>,
        /// Run at each read of the clock on the worker's thread, until it
        /// answers `true`.
        worker_hook: Arc<std::sync::Mutex<Option<WorkerHook>>>,
    }

    type WorkerHook = Box<dyn FnMut() -> bool + Send>;

    impl FakeClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                offset_ns: Arc::default(),
                worker_hook: Arc::default(),
            }
        }

        /// Runs `hook` when the worker next reads the clock, and at each
        /// read after that until it answers `true`: the worker reads it
        /// between taking a request and admitting it, so a test can act
        /// exactly there. The hook must not read this clock.
        fn at_the_workers_clock_read(&self, hook: impl FnMut() -> bool + Send + 'static) {
            *self.worker_hook.lock().unwrap() = Some(Box::new(hook));
        }

        fn advance(&self, by: Duration) {
            self.offset_ns
                .fetch_add(by.as_nanos() as u64, Ordering::SeqCst);
        }

        /// How far it has been advanced in all.
        fn advanced(&self) -> Duration {
            Duration::from_nanos(self.offset_ns.load(Ordering::SeqCst))
        }

        fn shared(&self) -> SharedClock {
            Arc::new(self.clone())
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            if std::thread::current().name() == Some(WORKER_THREAD) {
                let mut hook = self.worker_hook.lock().unwrap();
                if hook.as_mut().is_some_and(|hook| hook()) {
                    *hook = None;
                }
            }
            self.base + self.advanced()
        }
    }

    // =========================================================================
    // The rules, given values (#420)
    // =========================================================================

    #[test]
    fn the_default_rule_is_a_two_second_deadline_and_three_misses() {
        assert_eq!(TILE_DEADLINE, Duration::from_secs(2));
        assert_eq!(MISSES_BEFORE_FAILED, 3);
        assert_eq!(HangRule::default(), RULE);
    }

    /// A request is waited out strictly past the deadline.
    #[test]
    fn a_request_is_waited_out_past_the_deadline() {
        let ms = Duration::from_millis;
        for (deadline, queue_wait, waited_out) in [
            (ms(2000), Duration::ZERO, false),
            (ms(2000), ms(1999), false),
            (ms(2000), ms(2000), false),
            (ms(2000), ms(2001), true),
            (ms(2000), ms(60_000), true),
            (ms(1000), ms(1001), true),
            (ms(1000), ms(999), false),
        ] {
            let rule = HangRule {
                deadline,
                misses: 3,
            };
            assert_eq!(
                rule.waited_out(queue_wait),
                waited_out,
                "{queue_wait:?} in the queue against a {deadline:?} deadline"
            );
        }
    }

    /// A demand caller leaves for the CPU (#529) only when it has waited
    /// out the deadline and the oldest tile in flight is late: either alone
    /// keeps it waiting, and so does an idle GPU. Catches: a caller that
    /// leaves a GPU working in time, or one that stays behind a late tile.
    #[test]
    fn a_caller_leaves_only_when_it_waited_out_the_deadline_behind_a_late_tile() {
        let ms = Duration::from_millis;
        for (waited, oldest_ran, leaves) in [
            (ms(2001), Some(ms(2000)), true),
            (ms(5000), Some(ms(5000)), true),
            (ms(2000), Some(ms(5000)), false),
            (ms(5000), Some(ms(1999)), false),
            (ms(5000), None, false),
        ] {
            assert_eq!(
                RULE.behind_a_late_tile(waited, oldest_ran),
                leaves,
                "waited {waited:?}, oldest ran {oldest_ran:?}"
            );
        }
    }

    /// A tile is late at the deadline or past it.
    #[test]
    fn a_tile_is_late_at_the_deadline_or_past_it() {
        let ms = Duration::from_millis;
        for (deadline, took, late) in [
            (ms(2000), Duration::ZERO, false),
            (ms(2000), ms(1999), false),
            (ms(2000), ms(2000), true),
            (ms(2000), ms(2001), true),
            (ms(1000), ms(1000), true),
            (ms(1000), ms(999), false),
        ] {
            let rule = HangRule {
                deadline,
                misses: 3,
            };
            assert_eq!(
                rule.is_late(took),
                late,
                "a tile of {took:?} against a {deadline:?} deadline"
            );
        }
    }

    /// One tile as [`Misses::judge`] sees it: its processor time, and its
    /// error if it failed.
    type Tile = (Duration, Option<&'static str>);

    /// The verdict on each tile of `tiles`, in order, from fresh misses.
    fn verdicts(rule: HangRule, tiles: &[Tile]) -> Vec<Verdict> {
        let mut misses = Misses::default();
        tiles
            .iter()
            .map(|&(took, error)| misses.judge(rule, took, error.map(str::to_string)))
            .collect()
    }

    fn failed(reason: &str, hung: bool) -> Verdict {
        Verdict::Failed {
            reason: reason.to_string(),
            hung,
        }
    }

    /// Given the misses so far and one more tile, the verdict: in time,
    /// a miss (late or failed in time), or the GPU failed with its reason
    /// and whether any miss ran late.
    #[test]
    fn misses_judge_each_tile() {
        use Verdict::{InTime, Missed};
        let late = Missed { late: true };
        let fail = Missed { late: false };
        let ok = (IN_TIME, None);
        let slow = (LATE, None);
        let deadline = (TILE_DEADLINE, None);
        let error = |e: &'static str| -> Tile { (Duration::ZERO, Some(e)) };
        let missed_3 = "3 tiles in a row missed the GPU's 2000 ms deadline";
        let cases: &[(&str, &[Tile], Vec<Verdict>)] = &[
            ("in time", &[ok], vec![InTime]),
            ("late", &[slow], vec![late.clone()]),
            ("at the deadline", &[deadline], vec![late.clone()]),
            ("failed in time", &[error("e")], vec![fail.clone()]),
            (
                "two misses and a late tile",
                &[slow, slow, slow],
                vec![late.clone(), late.clone(), failed(missed_3, true)],
            ),
            (
                "two misses and a tile at the deadline",
                &[slow, slow, deadline],
                vec![late.clone(), late.clone(), failed(missed_3, true)],
            ),
            (
                "two failures and a third",
                &[error("e1"), error("e2"), error("e3")],
                vec![
                    fail.clone(),
                    fail.clone(),
                    failed(
                        "3 tiles in a row failed on the GPU, the last with: e3",
                        false,
                    ),
                ],
            ),
            (
                "failed, late, failed",
                &[error("e1"), slow, error("e3")],
                vec![
                    fail.clone(),
                    late.clone(),
                    failed(
                        "3 tiles in a row failed on the GPU or missed its 2000 ms deadline, \
                         the last failure: e3",
                        true,
                    ),
                ],
            ),
            (
                "late tiles that also failed count as late",
                &[
                    (LATE, Some("poll timed out")),
                    (LATE, Some("poll timed out")),
                    (LATE, Some("poll timed out")),
                ],
                vec![late.clone(), late.clone(), failed(missed_3, true)],
            ),
            (
                "a tile in time clears the misses",
                &[slow, slow, ok, slow, slow],
                vec![
                    late.clone(),
                    late.clone(),
                    InTime,
                    late.clone(),
                    late.clone(),
                ],
            ),
            (
                "a tile in time clears the failures",
                &[error("e"), error("e"), ok, error("e"), error("e")],
                vec![
                    fail.clone(),
                    fail.clone(),
                    InTime,
                    fail.clone(),
                    fail.clone(),
                ],
            ),
            (
                "a tile just inside the deadline is in time",
                &[slow, slow, ok],
                vec![late.clone(), late.clone(), InTime],
            ),
        ];
        for (case, tiles, expected) in cases {
            assert_eq!(&verdicts(RULE, tiles), expected, "{case}");
        }
    }

    /// The number of misses that fail the GPU is the rule's.
    #[test]
    fn the_rule_says_how_many_misses_fail_the_gpu() {
        let slow = (LATE, None);
        let one = HangRule {
            deadline: TILE_DEADLINE,
            misses: 1,
        };
        assert_eq!(
            verdicts(one, &[slow]),
            [failed(
                "1 tiles in a row missed the GPU's 2000 ms deadline",
                true
            )]
        );
        let five = HangRule {
            deadline: TILE_DEADLINE,
            misses: 5,
        };
        let v = verdicts(five, &[slow; 5]);
        assert_eq!(v[3], Verdict::Missed { late: true });
        assert_eq!(
            v[4],
            failed("5 tiles in a row missed the GPU's 2000 ms deadline", true)
        );
    }

    /// Given how the loop ended, what becomes of the processor: left
    /// undropped after a panic or a hang, dropped otherwise.
    #[test]
    fn how_the_loop_ended_decides_whether_the_processor_is_dropped() {
        for (end, ending) in [
            (LoopEnd::ShutDown, Ending::Release),
            (LoopEnd::Closed, Ending::Release),
            (LoopEnd::DeviceLost, Ending::Release),
            (LoopEnd::Missed { hung: false }, Ending::Release),
            (LoopEnd::Missed { hung: true }, Ending::Abandon),
            (LoopEnd::Panicked, Ending::Abandon),
            (LoopEnd::Stuck, Ending::Abandon),
            (LoopEnd::TrialFailed { abandon: true }, Ending::Abandon),
            (LoopEnd::TrialFailed { abandon: false }, Ending::Release),
        ] {
            assert_eq!(end.ending(), ending, "{end:?}");
        }
    }

    /// A GPU found stuck (#529) keeps its device undropped whatever ended
    /// the loop: the worker can have seen the stuck GPU's failure as a lost
    /// device, or a shutdown, a moment before it was marked stuck. The
    /// stuck mark comes before the failure, so whoever sees one sees both.
    /// Catches: a stuck GPU's device dropped after a `DeviceLost` or
    /// `ShutDown` end, or the mark set after the failure.
    #[test]
    fn a_stuck_gpus_device_is_left_undropped_however_the_loop_ended() {
        use super::inner::ending_of;
        let healthy = SharedGpuHealth::new();
        let stuck = SharedGpuHealth::new();
        assert!(stuck.fail_stuck("GPU stuck: test"));
        for end in [
            LoopEnd::ShutDown,
            LoopEnd::Closed,
            LoopEnd::DeviceLost,
            LoopEnd::Missed { hung: false },
            LoopEnd::TrialFailed { abandon: false },
        ] {
            assert_eq!(ending_of(end, &healthy), Ending::Release, "{end:?}");
            assert_eq!(ending_of(end, &stuck), Ending::Abandon, "{end:?}");
        }
    }

    /// Given how a tile ended, whether the GPU processor keeps its
    /// resources for the next (#423 review): only after a success. A tile
    /// that timed out, failed its map or failed in any other way leaves
    /// the next tile to fresh ones.
    #[test]
    fn the_kept_resources_survive_a_good_tile_only() {
        let failed = |message: &str| Err(DdsError::CompressionFailed(message.to_string()));
        for (case, outcome, after) in [
            ("encoded", Ok(()), AfterTile::Keep),
            (
                "poll timed out",
                failed("GPU poll timed out at the tile's deadline, level 0"),
                AfterTile::Discard,
            ),
            (
                "map failed",
                failed("buffer mapping failed: Buffer is still mapped"),
                AfterTile::Discard,
            ),
            (
                "mapped range",
                failed("mapped range unavailable: out of range"),
                AfterTile::Discard,
            ),
            (
                "poll failed",
                failed("GPU poll failed: lost"),
                AfterTile::Discard,
            ),
            (
                "chain short of its slots",
                failed("the chain does not fill the file"),
                AfterTile::Discard,
            ),
            (
                "unsupported format",
                Err(DdsError::UnsupportedFormat("BC3".to_string())),
                AfterTile::Discard,
            ),
            (
                "bad dimensions",
                Err(DdsError::InvalidDimensions(0, 4)),
                AfterTile::Discard,
            ),
        ] {
            assert_eq!(AfterTile::of(&outcome), after, "{case}");
        }
    }

    // =========================================================================
    // Test processors: the real worker loop around fake tile work
    // =========================================================================

    /// Compresses with the software kernel: real output, no GPU.
    struct SoftwareProcessor;

    impl TileProcessor for SoftwareProcessor {
        fn process(
            &mut self,
            image: RgbaImage,
            format: DdsFormat,
            levels: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            crate::dds::encoder::compress_chain_into(
                &SoftwareCompressor,
                MipmapStream::new(image, levels),
                format,
                payload,
            )
        }
    }

    /// Tile work given as a closure, for processors that panic, take fake
    /// time, fail, wait on a gate or record order. Writes nothing into the
    /// payload: its zeros stand for the chain.
    struct FnProcessor<F>(F);

    impl<F> TileProcessor for FnProcessor<F>
    where
        F: FnMut(RgbaImage, &mut GpuTileTiming) -> Result<(), DdsError> + Send,
    {
        fn process(
            &mut self,
            image: RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _deadline: Instant,
            timing: &mut GpuTileTiming,
            _payload: &mut [u8],
        ) -> Result<(), DdsError> {
            (self.0)(image, timing)
        }
    }

    /// Every tile takes `took` on `clock`, counted in `calls`, and succeeds.
    fn taking(clock: &FakeClock, took: Duration, calls: &Arc<AtomicUsize>) -> impl TileProcessor {
        let (clock, calls) = (clock.clone(), Arc::clone(calls));
        FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            calls.fetch_add(1, Ordering::SeqCst);
            clock.advance(took);
            Ok(())
        })
    }

    /// A processor that waits for the test's word before each tile, so the
    /// test can queue requests behind a tile the worker has already taken.
    /// A dropped sender lets every tile through. With `starts`, it reports
    /// each tile's width as it reaches the gate: the worker has then
    /// claimed the request and is inside the processor.
    struct Gated<P> {
        inner: P,
        gate: std::sync::mpsc::Receiver<()>,
        starts: Option<mpsc::UnboundedSender<u32>>,
    }

    impl<P: TileProcessor> TileProcessor for Gated<P> {
        fn process(
            &mut self,
            image: RgbaImage,
            format: DdsFormat,
            levels: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            if let Some(starts) = &self.starts {
                let _ = starts.send(image.width());
            }
            let _ = self.gate.recv();
            self.inner
                .process(image, format, levels, deadline, timing, payload)
        }
    }

    /// `inner` behind a gate, and the sender that lets one tile through
    /// per message.
    fn gated<P: TileProcessor>(inner: P) -> (Gated<P>, std::sync::mpsc::Sender<()>) {
        let (open, gate) = std::sync::mpsc::channel();
        let starts = None;
        (
            Gated {
                inner,
                gate,
                starts,
            },
            open,
        )
    }

    /// [`gated`], reporting each tile's width as it starts ([`next_start`]).
    fn gated_reporting<P: TileProcessor>(
        inner: P,
    ) -> (
        Gated<P>,
        std::sync::mpsc::Sender<()>,
        mpsc::UnboundedReceiver<u32>,
    ) {
        let (processor, open) = gated(inner);
        let (starts_tx, starts) = mpsc::unbounded_channel();
        let processor = Gated {
            starts: Some(starts_tx),
            ..processor
        };
        (processor, open, starts)
    }

    /// The width of the next tile the processor started, within the guard.
    async fn next_start(starts: &mut mpsc::UnboundedReceiver<u32>) -> u32 {
        tokio::time::timeout(GUARD, starts.recv())
            .await
            .expect("a tile starts within the guard")
            .expect("the worker is alive")
    }

    /// The worker loop around `processor` on `clock`, with the production
    /// rule.
    fn spawn_with<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        clock: &FakeClock,
    ) -> GpuWorkerHandle {
        spawn_tile_worker_with_clock(processor, queues, shutdown, health, RULE, clock.shared())
    }

    /// The DDS file of a `width` x `height` BC1 tile of `levels` levels,
    /// its header written as the encoder writes it.
    fn file(width: u32, height: u32, levels: usize) -> Vec<u8> {
        let levels = levels as u32;
        let len = crate::dds::layout::file_len(width, height, levels, DdsFormat::BC1);
        let mut file = vec![0; len];
        file[..crate::dds::layout::HEADER_LEN].copy_from_slice(
            &crate::dds::DdsHeader::new(width, height, levels, DdsFormat::BC1).to_bytes(),
        );
        file
    }

    /// The file of one `width` x 4 level: one BC1 block (8 bytes) per 4
    /// pixels of width after the header.
    fn file_len_of(width: u32) -> usize {
        crate::dds::layout::HEADER_LEN + 8 * width.div_ceil(4) as usize
    }

    /// A request stamped now on `clock`, whose image is `width` pixels wide
    /// so a processor can tell requests apart, and the receiver of its
    /// reply.
    fn request(
        clock: &FakeClock,
        width: u32,
    ) -> (GpuEncodeRequest, oneshot::Receiver<GpuEncodeReply>) {
        GpuEncodeRequest::new(
            RgbaImage::new(width, 4),
            DdsFormat::BC1,
            1,
            file(width, 4, 1),
            clock.now(),
            CancellationToken::new(),
        )
    }

    /// Queues requests of the given widths, stamped now on `clock`.
    fn queue(
        tx: &mpsc::Sender<GpuEncodeRequest>,
        clock: &FakeClock,
        widths: &[u32],
    ) -> Vec<oneshot::Receiver<GpuEncodeReply>> {
        widths
            .iter()
            .map(|&w| {
                let (req, reply) = request(clock, w);
                tx.try_send(req).expect("channel has room");
                reply
            })
            .collect()
    }

    /// Queues one request of `width`.
    fn one(
        tx: &mpsc::Sender<GpuEncodeRequest>,
        clock: &FakeClock,
        width: u32,
    ) -> oneshot::Receiver<GpuEncodeReply> {
        queue(tx, clock, &[width]).pop().unwrap()
    }

    /// Queues one request of `width` that waited `waited` before the worker
    /// can take it: stamped, then the clock advanced, then sent. An idle
    /// worker takes it with exactly that wait.
    fn one_after(
        tx: &mpsc::Sender<GpuEncodeRequest>,
        clock: &FakeClock,
        width: u32,
        waited: Duration,
    ) -> oneshot::Receiver<GpuEncodeReply> {
        let (req, reply) = request(clock, width);
        clock.advance(waited);
        tx.try_send(req).expect("channel has room");
        reply
    }

    async fn reply_of(reply: oneshot::Receiver<GpuEncodeReply>) -> GpuEncodeReply {
        tokio::time::timeout(GUARD, reply)
            .await
            .expect("a reply within the guard")
            .expect("the worker answered")
    }

    /// The processor's result and timing; panics on a handed-back reply.
    fn processed(reply: GpuEncodeReply) -> (Result<Vec<u8>, DdsError>, GpuTileTiming) {
        match reply {
            GpuEncodeReply::Processed { result, timing } => (result, timing),
            GpuEncodeReply::Returned { reason, .. } => {
                panic!("expected a processed tile, it was handed back: {reason}")
            }
            GpuEncodeReply::Cancelled => panic!("expected a processed tile, it was cancelled"),
            GpuEncodeReply::Yielded(_) => panic!("expected a processed tile, it yielded"),
        }
    }

    /// The worker's answer to a tile sent with a slot; panics on a tile
    /// that yielded its slot.
    fn answered(outcome: TileOutcome) -> TileEnd {
        match outcome {
            TileOutcome::Answered(outcome) => outcome,
            TileOutcome::Yielded(_) => panic!("expected an answer, the tile yielded its slot"),
        }
    }

    /// The image and reason of a handed-back reply; panics otherwise.
    fn returned(reply: GpuEncodeReply) -> (RgbaImage, String) {
        match reply {
            GpuEncodeReply::Returned { image, reason } => (image, reason),
            other => panic!("expected the image back, got {other:?}"),
        }
    }

    fn error_text(result: &Result<Vec<u8>, DdsError>) -> String {
        result.as_ref().expect_err("the request failed").to_string()
    }

    /// The system tests' generous guard on a reply or a loop's end, the
    /// worker on its own thread: never the thing under test, and far from
    /// any expected time.
    const GUARD: Duration = Duration::from_secs(5);

    async fn loop_ends(mut handle: GpuWorkerHandle) {
        handle
            .wait(GUARD)
            .await
            .expect("the worker loop ended within the guard")
            .expect("the worker loop itself never panics");
    }

    /// Waits until `done` holds, polling; fails after the guard. A failure
    /// guard on a state, never a measure of time.
    async fn waits_for(what: &str, mut done: impl FnMut() -> bool) {
        // Real time here only bounds a wait for a state, as a guard.
        let give_up = Instant::now() + GUARD;
        while !done() {
            assert!(Instant::now() < give_up, "{what}: not within the guard");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// One tile through `channel`'s one operation
    /// ([`GpuEncoderChannel::send_tile`]), read as these tests read a
    /// request's outcome. The write of level 0, when the channel has upload
    /// slots, runs on the polling thread. The future does nothing until it
    /// is polled.
    fn submit_chain(
        channel: &GpuEncoderChannel,
        image: RgbaImage,
        format: DdsFormat,
        mipmap_count: usize,
        output: Vec<u8>,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        Box::pin(async move {
            let tile = TileForGpu {
                image,
                format,
                mipmap_count,
                output,
                reservation: None,
                in_depth: None,
            };
            let sent = channel.send_tile(tile, &cancel, &Inline).await;
            let end = match sent {
                Ok(end) => end?,
                Err(never) => match never {},
            };
            if let TileEnd::Cpu {
                why: CpuWhy::Sooner,
                ..
            } = &end
            {
                unreachable!("only the check at the send moves a tile to the CPU");
            }
            Ok(end)
        })
    }

    /// [`submit_chain`] on the calling thread, which it blocks until the
    /// tile ends; nothing cancels the tile.
    fn compress_chain(
        channel: &GpuEncoderChannel,
        image: RgbaImage,
        format: DdsFormat,
        mipmap_count: usize,
        output: Vec<u8>,
    ) -> Result<TileEnd, DdsError> {
        pollster::block_on(submit_chain(
            channel,
            image,
            format,
            mipmap_count,
            output,
            CancellationToken::new(),
        ))
    }

    /// The compressed chain of an outcome; panics on a handed-back image.
    fn compressed(outcome: Result<TileEnd, DdsError>) -> Result<Vec<u8>, DdsError> {
        outcome.map(|outcome| match outcome {
            TileEnd::Encoded(data) => data,
            TileEnd::Cpu { why, .. } => {
                panic!("expected the GPU's chain, the image was handed back: {why:?}")
            }
            TileEnd::Cancelled | TileEnd::CancelledAfterStart { .. } => {
                panic!("expected the GPU's chain, it was cancelled")
            }
            TileEnd::Rebuild { why } => {
                panic!("expected the GPU's chain, the GPU failed the tile: {why}")
            }
        })
    }

    /// Why the GPU failed a tile it took, which its caller builds again
    /// from its chunks (#531); panics on any other end.
    fn rebuilt(outcome: Result<TileEnd, DdsError>) -> String {
        match outcome {
            Ok(TileEnd::Rebuild { why }) => why,
            other => panic!("expected the tile to be built again, got {other:?}"),
        }
    }

    // =========================================================================
    // The worker loop (#419 item 4, failure behaviour changed by #420)
    // =========================================================================

    /// #419 pinned the old behaviour here (every queued request failed with
    /// "terminated after panic"). Since #420 the request in progress still
    /// fails with the panic's message, but the queued ones come back with
    /// their images, the health turns Failed with the panic's message, and
    /// the loop ends with the channel closed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_fails_the_tile_in_progress_and_hands_the_queue_back() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let processor = FnProcessor(move |image: RgbaImage, _: &mut GpuTileTiming| {
            seen.fetch_add(1, Ordering::SeqCst);
            panic!("kernel asserted on width {}", image.width())
        });
        let health = SharedGpuHealth::new();

        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        loop_ends(handle).await;

        let mut replies = replies.into_iter();
        let (first, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            error_text(&first),
            "Compression failed: GPU worker panicked: kernel asserted on width 4"
        );
        for (reply, width) in replies.zip([8, 12]) {
            let (image, reason) = returned(reply_of(reply).await);
            assert_eq!(image.width(), width, "each caller gets its own image");
            assert_eq!(reason, "GPU worker panicked: kernel asserted on width 4");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one tile was started");
        assert_eq!(
            health.health(),
            GpuHealth::Failed {
                reason: "GPU worker panicked: kernel asserted on width 4".to_string()
            }
        );
        assert!(tx.is_closed(), "the receiver is gone with the loop");
    }

    /// The loop on this thread, as the worker's blocking thread runs it.
    fn run_worker_loop_here<P: TileProcessor>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        health: SharedGpuHealth,
        clock: &FakeClock,
    ) -> LoopEnd {
        super::inner::run_worker_loop(
            processor,
            queues.into(),
            CancellationToken::new(),
            health,
            RULE,
            clock.shared(),
            UnitWorker::detached(),
        )
    }

    /// A device lost while the worker is idle (the callback fails the
    /// health from another thread) ends the loop and hands back what is
    /// queued; nothing more reaches the processor.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_device_lost_while_idle_ends_the_loop() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_with(
            taking(&clock, Duration::ZERO, &calls),
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        // One tile answered: the loop is running, and idle once more.
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();

        device_lost(&health, wgpu::DeviceLostReason::Unknown, "driver reset");
        loop_ends(handle).await;

        assert!(tx.is_closed());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "nothing after the loss");
        let channel = Arc::new(
            GpuEncoderChannel::new(tx, health, CancellationToken::new()).with_clock(clock.shared()),
        );
        let (image, reason) = returned_by(&channel, 8);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "GPU device lost: driver reset");
    }

    /// An idle loop runs until shut down, then ends.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn shutdown_stops_an_idle_loop() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            SoftwareProcessor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );
        // One tile answered: nothing that ends the loop has happened, so
        // it is still running.
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        assert!(!handle.is_finished(), "an idle loop waits for work");

        shutdown.cancel();
        loop_ends(handle).await;
    }

    /// Shutdown is seen between tiles: the tile in progress is finished and
    /// answered, the queued one is never started and fails (#464).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn shutdown_stops_a_busy_loop_after_its_tile() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut replies = queue(&tx, &clock, &[4, 8]).into_iter();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<u32>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let processor = FnProcessor(move |image: RgbaImage, _: &mut GpuTileTiming| {
            started_tx.send(image.width()).unwrap();
            release_rx.recv().unwrap();
            Ok(())
        });
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            processor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );

        let started = tokio::task::spawn_blocking(move || {
            let first = started_rx.recv_timeout(GUARD);
            (first, started_rx)
        });
        let (first, started_rx) = started.await.unwrap();
        assert_eq!(first, Ok(4), "the first request is in progress");

        // Cancelled while the tile is in the processor.
        shutdown.cancel();
        release_tx.send(()).unwrap();
        loop_ends(handle).await;

        let (first, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            first.unwrap().len(),
            file_len_of(4),
            "the busy tile is answered"
        );
        let (queued, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            error_text(&queued),
            "Compression failed: GPU worker shut down"
        );
        assert!(
            started_rx.try_recv().is_err(),
            "the queued request was never started"
        );
    }

    /// A request sent while the shutdown drains the queue is answered
    /// (#464, reported in #459). Its sender reserved its slot before the
    /// drain began and sends after the worker closed the channel: a drain
    /// that stopped at an empty queue, dropping the receiver, left the
    /// request in a channel nobody reads, and `GpuEncoderChannel` keeps its
    /// sender for the session, so the caller waited forever.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn shutdown_answers_a_request_sent_while_the_queue_drains() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let permit = tx.clone().reserve_owned().await.expect("a free slot");
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            SoftwareProcessor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );

        shutdown.cancel();
        // The drain closes the channel first.
        tokio::time::timeout(GUARD, tx.closed())
            .await
            .expect("the worker closed its channel");
        let (late, reply) = request(&clock, 4);
        permit.send(late);

        let (result, _) = processed(reply_of(reply).await);
        assert_eq!(
            error_text(&result),
            "Compression failed: GPU worker shut down"
        );
        loop_ends(handle).await;
        drop(tx);
    }

    /// The same after a panic (#464): a request sent while the failed
    /// worker drains its queue comes back with its image (#420).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_answers_a_request_sent_while_the_queue_drains() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let permit = tx.clone().reserve_owned().await.expect("a free slot");
        let in_progress = one(&tx, &clock, 4);
        let handle = spawn_with(
            FnProcessor(
                |_: RgbaImage, _: &mut GpuTileTiming| -> Result<(), DdsError> {
                    panic!("device lost")
                },
            ),
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );

        // The drain closes the channel first.
        tokio::time::timeout(GUARD, tx.closed())
            .await
            .expect("the worker closed its channel");
        let (late, reply) = request(&clock, 8);
        permit.send(late);

        let (image, reason) = returned(reply_of(reply).await);
        assert_eq!(
            (image.width(), reason.as_str()),
            (8, "GPU worker panicked: device lost")
        );
        assert!(processed(reply_of(in_progress).await).0.is_err());
        loop_ends(handle).await;
        drop(tx);
    }

    /// Requests already buffered are still served after the last sender is
    /// dropped; then the loop ends.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn closed_channel_ends_the_loop_after_the_buffered_requests() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        drop(tx);

        let handle = spawn_with(
            SoftwareProcessor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        loop_ends(handle).await;

        // One BC1 block per 4 x 4: 8 bytes for the 4-wide, 16 for the 8-wide.
        let mut lengths = Vec::new();
        for reply in replies {
            lengths.push(processed(reply_of(reply).await).0.unwrap().len());
        }
        assert_eq!(lengths, [file_len_of(4), file_len_of(8)]);
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn closed_channel_ends_an_idle_loop() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let handle = spawn_with(
            SoftwareProcessor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        // One tile answered: the loop is running, and idle once more.
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        drop(tx);
        loop_ends(handle).await;
    }

    /// The loop times the queue wait and the processor's call on its clock,
    /// and passes the processor's own stages through. Four requests queued
    /// together, each tile taking `TILE`: the one at position `i` waited
    /// exactly the `i` tiles ahead of it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn timings_are_filled_and_queue_wait_grows_with_queue_position() {
        const TILE: Duration = Duration::from_millis(20);
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12, 16]);
        let ticking = clock.clone();
        let processor = FnProcessor(move |_: RgbaImage, timing: &mut GpuTileTiming| {
            ticking.advance(TILE);
            timing.gpu_mips = Some(Duration::from_millis(1));
            timing.upload = Duration::from_millis(2);
            timing.gpu = Duration::from_millis(3);
            timing.readback = Duration::from_millis(4);
            Ok(())
        });
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );

        for (i, reply) in replies.into_iter().enumerate() {
            let (result, t) = processed(reply_of(reply).await);
            assert!(result.is_ok());
            assert_eq!(
                (t.gpu_mips, t.upload, t.gpu, t.readback),
                (
                    Some(Duration::from_millis(1)),
                    Duration::from_millis(2),
                    Duration::from_millis(3),
                    Duration::from_millis(4)
                ),
                "the processor's stages reach the caller"
            );
            assert_eq!(t.process, TILE, "process is the call");
            assert_eq!(t.queue_wait, TILE * i as u32, "position {i}");
        }
    }

    // =========================================================================
    // Two lanes, demand first (#421)
    // =========================================================================

    /// Raw senders for both lanes and the worker's side, each channel
    /// holding [`CHANNEL_CAPACITY`] requests.
    fn lanes() -> (
        mpsc::Sender<GpuEncodeRequest>,
        mpsc::Sender<GpuEncodeRequest>,
        WorkerQueues,
    ) {
        let (demand_tx, demand_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (prefetch_tx, prefetch_rx) = mpsc::channel(CHANNEL_CAPACITY);
        (
            demand_tx,
            prefetch_tx,
            WorkerQueues::new(demand_rx, prefetch_rx),
        )
    }

    /// The widths of the tiles a processor started, in order.
    type Started = Arc<std::sync::Mutex<Vec<u32>>>;

    /// A processor that records each tile's width and succeeds at once.
    fn recording() -> (impl TileProcessor, Started) {
        let started = Started::default();
        let seen = Arc::clone(&started);
        let processor = FnProcessor(move |image: RgbaImage, _: &mut GpuTileTiming| {
            seen.lock().unwrap().push(image.width());
            Ok(())
        });
        (processor, started)
    }

    /// Whether the worker has taken every request `tx` sent: none is left
    /// buffered.
    fn all_taken(tx: &mpsc::Sender<GpuEncodeRequest>) -> bool {
        tx.capacity() == tx.max_capacity()
    }

    /// The lane rule, given each channel's state: demand whenever it holds
    /// a request, prefetch only while demand holds none, the end only when
    /// both are closed and empty.
    #[test]
    fn the_next_take_is_demand_first_and_prefetch_only_when_demand_is_empty() {
        use QueueState::{Closed, Empty, Ready};
        let demand = NextTake::Take(GpuLane::Demand);
        let prefetch = NextTake::Take(GpuLane::Prefetch);
        for (d, p, next) in [
            (Ready, Ready, demand),
            (Ready, Empty, demand),
            (Ready, Closed, demand),
            (Empty, Ready, prefetch),
            (Closed, Ready, prefetch),
            (Empty, Empty, NextTake::Wait),
            (Empty, Closed, NextTake::Wait),
            (Closed, Empty, NextTake::Wait),
            (Closed, Closed, NextTake::End),
        ] {
            assert_eq!(next_take(d, p, false), next, "demand {d:?}, prefetch {p:?}");
        }
    }

    /// While a demand tile is coming a queued prefetch request is held for
    /// it, and nothing else changes: a queued demand request is taken, an
    /// empty prefetch channel is waited on, and a closed demand channel,
    /// through which nothing can come, holds nothing back. Catches: the
    /// prefetch tile written ahead begun in front of the demand tile
    /// (#421), and a hold that outlives the demand channel.
    #[test]
    fn a_prefetch_request_is_held_while_a_demand_tile_is_coming() {
        use QueueState::{Closed, Empty, Ready};
        let demand = NextTake::Take(GpuLane::Demand);
        let prefetch = NextTake::Take(GpuLane::Prefetch);
        for (d, p, next) in [
            (Ready, Ready, demand),
            (Ready, Empty, demand),
            (Ready, Closed, demand),
            (Empty, Ready, NextTake::Hold),
            (Closed, Ready, prefetch),
            (Empty, Empty, NextTake::Wait),
            (Empty, Closed, NextTake::Wait),
            (Closed, Empty, NextTake::Wait),
            (Closed, Closed, NextTake::End),
        ] {
            assert_eq!(next_take(d, p, true), next, "demand {d:?}, prefetch {p:?}");
        }
    }

    /// Only demand has a deadline: the queue-age valve and the hand-back
    /// behind a late tile are for the FUSE timeout (#421).
    #[test]
    fn only_the_demand_lane_has_a_deadline() {
        assert!(GpuLane::Demand.has_deadline());
        assert!(!GpuLane::Prefetch.has_deadline());
    }

    /// The acceptance test of #421, through the real loop: while the worker
    /// is busy with a prefetch tile, 14 prefetch requests and then one
    /// demand request are queued (14 is the prefetch lane's CPU pool at
    /// reference sizing). The demand request is the next one processed: the
    /// most it waited behind prefetch is the one tile in progress.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_request_is_taken_before_the_prefetch_queue_ahead_of_it() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let (inner, started) = recording();
        let (processor, open) = gated(inner);
        let mut replies = queue(&prefetch_tx, &clock, &[1000]);
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        waits_for("the busy tile is taken", || all_taken(&prefetch_tx)).await;

        let prefetch: Vec<u32> = (1..=14).map(|i| 4 * i).collect();
        replies.extend(queue(&prefetch_tx, &clock, &prefetch));
        replies.extend(queue(&demand_tx, &clock, &[2000]));
        drop(open);
        for reply in replies {
            processed(reply_of(reply).await).0.unwrap();
        }

        let order = started.lock().unwrap().clone();
        let expected: Vec<u32> = [1000, 2000].into_iter().chain(prefetch).collect();
        assert_eq!(
            order, expected,
            "the demand tile is next after the busy one"
        );
    }

    /// The queue-age valve applies to the demand channel only (#421): a
    /// prefetch request that waited past the deadline is still processed on
    /// the GPU, while a demand request that waited as long is handed back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_prefetch_request_past_the_deadline_is_processed_and_a_demand_one_handed_back() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let (stale_demand, demand_reply) = request(&clock, 4);
        let (stale_prefetch, prefetch_reply) = request(&clock, 8);
        clock.advance(LATE);
        demand_tx.try_send(stale_demand).unwrap();
        prefetch_tx.try_send(stale_prefetch).unwrap();
        let (processor, started) = recording();
        let health = SharedGpuHealth::new();
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        let (image, reason) = returned(reply_of(demand_reply).await);
        assert_eq!(image.width(), 4);
        assert!(reason.starts_with("waited "), "{reason}");
        let (result, timing) = processed(reply_of(prefetch_reply).await);
        assert!(result.is_ok(), "the prefetch tile is encoded");
        assert_eq!(timing.queue_wait, LATE);
        assert_eq!(
            *started.lock().unwrap(),
            [8],
            "only prefetch reached the GPU"
        );
        assert_eq!(health.health(), GpuHealth::Healthy);
    }

    /// A late tile hands back the demand requests queued behind it, not the
    /// prefetch ones: prefetch has no deadline and waits for the GPU (#421).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_late_tile_hands_back_the_demand_queue_only() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let late = one(&demand_tx, &clock, 4);
        let queued_demand = one(&demand_tx, &clock, 8);
        let queued_prefetch = one(&prefetch_tx, &clock, 12);
        let calls = Arc::new(AtomicUsize::new(0));
        let health = SharedGpuHealth::new();
        let _worker = spawn_with(
            taking(&clock, LATE, &calls),
            queues,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        processed(reply_of(late).await).0.unwrap();
        let (image, reason) = returned(reply_of(queued_demand).await);
        assert_eq!(
            (image.width(), reason.as_str()),
            (8, "a GPU tile ahead of it missed its deadline")
        );
        processed(reply_of(queued_prefetch).await).0.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(health.health(), GpuHealth::Healthy, "two misses, not three");
    }

    /// A GPU failure hands back the queue of both lanes (#420, #421): every
    /// image comes back to its caller, and both channels are closed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_hands_back_the_queues_of_both_lanes() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let mut replies = queue(&demand_tx, &clock, &[4, 8]).into_iter();
        let prefetch_replies = queue(&prefetch_tx, &clock, &[12, 16]);
        let handle = spawn_with(
            FnProcessor(
                |_: RgbaImage, _: &mut GpuTileTiming| -> Result<(), DdsError> {
                    panic!("device lost")
                },
            ),
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        loop_ends(handle).await;

        assert!(processed(reply_of(replies.next().unwrap()).await)
            .0
            .is_err());
        for (reply, width) in replies.chain(prefetch_replies).zip([8, 12, 16]) {
            let (image, reason) = returned(reply_of(reply).await);
            assert_eq!(
                (image.width(), reason.as_str()),
                (width, "GPU worker panicked: device lost")
            );
        }
        assert!(demand_tx.is_closed() && prefetch_tx.is_closed());
    }

    /// Shutdown fails the queue of both lanes, and answers a prefetch
    /// request sent while the drain runs (#464 over two channels): its
    /// sender reserved a slot before the drain began.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn shutdown_answers_both_lanes_and_a_prefetch_request_sent_while_draining() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let permit = prefetch_tx
            .clone()
            .reserve_owned()
            .await
            .expect("a free slot");
        let (inner, started) = recording();
        let (processor, open) = gated(inner);
        let in_progress = one(&demand_tx, &clock, 4);
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            processor,
            queues,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );
        waits_for("the tile is taken", || all_taken(&demand_tx)).await;
        let queued_prefetch = one(&prefetch_tx, &clock, 8);
        let queued_demand = one(&demand_tx, &clock, 12);

        shutdown.cancel();
        open.send(()).unwrap();
        processed(reply_of(in_progress).await).0.unwrap();
        for reply in [queued_demand, queued_prefetch] {
            let (result, _) = processed(reply_of(reply).await);
            assert_eq!(
                error_text(&result),
                "Compression failed: GPU worker shut down"
            );
        }
        // The drain is now waiting on the reserved prefetch slot.
        assert!(!handle.is_finished());
        let (late, reply) = request(&clock, 16);
        permit.send(late);
        let (result, _) = processed(reply_of(reply).await);
        assert_eq!(
            error_text(&result),
            "Compression failed: GPU worker shut down"
        );
        loop_ends(handle).await;
        assert_eq!(*started.lock().unwrap(), [4], "nothing queued was started");
    }

    /// The loop ends when every sender of both channels is gone, not when
    /// one lane's are: with the demand senders dropped it still serves
    /// prefetch.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_loop_ends_only_when_both_lanes_are_closed() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let (processor, _) = recording();
        let handle = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        drop(demand_tx);

        processed(reply_of(one(&prefetch_tx, &clock, 4)).await)
            .0
            .unwrap();
        assert!(!handle.is_finished(), "the prefetch lane is still open");
        drop(prefetch_tx);
        loop_ends(handle).await;
    }

    /// Each channel holds what it was given, and at least one request. Both
    /// handles share the worker's health.
    #[test]
    fn each_lanes_channel_holds_its_capacity() {
        let health = SharedGpuHealth::new();
        let (channels, queues) = gpu_lanes(2, 14, health.clone(), CancellationToken::new());
        assert_eq!(queues.demand.max_capacity(), 2);
        assert_eq!(queues.prefetch.max_capacity(), 14);
        health.fail("test");
        assert!(channels.demand.health().is_failed());
        assert!(channels.prefetch.health().is_failed());

        let (_, queues) = gpu_lanes(0, 0, SharedGpuHealth::new(), CancellationToken::new());
        assert_eq!(queues.demand.max_capacity(), 1);
        assert_eq!(queues.prefetch.max_capacity(), 1);
    }

    #[test]
    fn the_lanes_are_named_in_the_log() {
        assert_eq!(GpuLane::Demand.name(), "demand");
        assert_eq!(GpuLane::Prefetch.name(), "prefetch");
    }

    // =========================================================================
    // A unit's load, as the worker publishes it (#475)
    // =========================================================================

    /// Tiles that take the given times on `clock`, in order, then 1 ms each.
    fn timed_tiles(clock: &FakeClock, times: &[u64]) -> impl TileProcessor {
        let clock = clock.clone();
        let mut times: std::collections::VecDeque<u64> = times.iter().copied().collect();
        FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            clock.advance(Duration::from_millis(times.pop_front().unwrap_or(1)));
            Ok(())
        })
    }

    /// The worker loop around `processor` on `clock`, publishing to `load`.
    fn spawn_for_unit<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        health: SharedGpuHealth,
        clock: &FakeClock,
        load: &Arc<GpuUnitLoad>,
    ) -> GpuWorkerHandle {
        try_spawn_unit_worker(
            processor,
            queues,
            CancellationToken::new(),
            health,
            RULE,
            clock.shared(),
            UnitWorker {
                load: Arc::clone(load),
                ..UnitWorker::detached()
            },
        )
        .expect("the OS starts the GPU worker's thread")
    }

    /// Three tiles queued before the worker starts are a backlog: each
    /// finish after the first is a period sample. Every tile of a depth-one
    /// processor begins with nothing in flight, so each is a latency sample.
    /// A tile after the queue ran dry moves `L` and leaves `P` alone.
    /// Catches: `L` or `P` not recorded, `P` recorded without a backlog,
    /// busy time or tile time not kept.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn lone_tiles_give_the_latency_and_a_backlog_gives_the_period() {
        let ms = Duration::from_millis;
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let worker = spawn_for_unit(
            timed_tiles(&clock, &[10, 10, 10, 30]),
            rx,
            SharedGpuHealth::new(),
            &clock,
            &load,
        );
        for reply in replies {
            processed(reply_of(reply).await).0.unwrap();
        }
        assert_eq!(load.latency.get(), Some(ms(10)));
        assert_eq!(
            load.period.get(),
            Some(ms(10)),
            "finishes 10 ms apart under a backlog"
        );
        assert_eq!(load.busy(clock.now()), ms(30));
        assert_eq!(load.tile_time(GpuLane::Demand), ms(30));
        assert_eq!(load.tile_time(GpuLane::Prefetch), Duration::ZERO);

        processed(reply_of(one(&tx, &clock, 16)).await).0.unwrap();
        assert_eq!(
            load.latency.get(),
            Some(ms(14)),
            "10 moved a fifth of the way to 30"
        );
        assert_eq!(
            load.period.get(),
            Some(ms(10)),
            "no backlog, no period sample"
        );
        assert_eq!(load.in_flight(), 0);
        drop(tx);
        loop_ends(worker).await;
    }

    /// A routed tile counts as waiting until the worker has it in flight.
    /// Catches: a reservation dropped before the tile is in flight (the
    /// unit would look idle between the two), or never dropped.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_routed_tile_waits_until_the_worker_has_it_in_flight() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = request(&clock, 4);
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        assert_eq!(load.waiting(GpuLane::Demand), 1, "routed, not taken");
        let (processor, open) = gated(timed_tiles(&clock, &[5]));
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        waits_for("the worker takes the tile", || {
            load.waiting(GpuLane::Demand) == 0
        })
        .await;
        assert_eq!(load.in_flight(), 1, "in flight before it stopped waiting");
        drop(open);
        processed(reply_of(reply).await).0.unwrap();
        assert_eq!(load.in_flight(), 0);
        drop(tx);
        loop_ends(worker).await;
    }

    /// A tile the worker hands back stops counting before its caller hears.
    /// Catches: a reservation left in a request the drain hands back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_handed_back_no_longer_waits() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let health = SharedGpuHealth::new();
        health.fail("test: the device was lost");
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = request(&clock, 4);
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        let worker = spawn_for_unit(timed_tiles(&clock, &[]), rx, health, &clock, &load);
        let (image, _) = returned(reply_of(reply).await);
        assert_eq!(image.width(), 4);
        assert_eq!(
            load.waiting(GpuLane::Demand),
            0,
            "counted out before the reply"
        );
        loop_ends(worker).await;
    }

    /// A panic empties the processor: nothing stays in flight.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn after_a_panic_nothing_is_in_flight() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let reply = one(&tx, &clock, 4);
        let processor = FnProcessor(
            |_: RgbaImage, _: &mut GpuTileTiming| -> Result<(), DdsError> {
                panic!("test: the kernel asserted")
            },
        );
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        let _ = reply_of(reply).await;
        loop_ends(worker).await;
        assert_eq!(load.in_flight(), 0);
    }

    /// The scheduled send carries the reservation into the channel.
    #[tokio::test]
    async fn a_scheduled_send_carries_its_reservation() {
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
        let channel = handle(tx);
        let send = channel.submit_tile(
            RgbaImage::new(4, 4),
            DdsFormat::BC1,
            1,
            file(4, 4, 1),
            CancellationToken::new(),
            RequestExtras {
                reservation: Some(load.reserve(GpuLane::Demand)),
                ..RequestExtras::default()
            },
        );
        let mut send = Box::pin(send);
        assert!(futures::poll!(&mut send).is_pending());
        let request = rx.try_recv().expect("sent");
        assert_eq!(
            request.reservation.as_ref().map(Reservation::lane),
            Some(GpuLane::Demand)
        );
        assert_eq!(load.waiting(GpuLane::Demand), 1);
        drop(request);
        assert_eq!(load.waiting(GpuLane::Demand), 0);
    }

    /// A request with a reservation on `load`, queued on `tx`.
    fn reserved(
        clock: &FakeClock,
        load: &Arc<GpuUnitLoad>,
        width: u32,
    ) -> (GpuEncodeRequest, oneshot::Receiver<GpuEncodeReply>) {
        let (req, reply) = request(clock, width);
        (req.with_reservation(load.reserve(GpuLane::Demand)), reply)
    }

    /// An idle worker has no backlog: a request left in the queue whose
    /// caller went away is not work, so the next tile, however much later,
    /// is not a period sample spanning the idle time.
    /// Catches: `backlogged` kept across an idle wait.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn an_idle_gap_is_not_a_period() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (r1, reply1) = request(&clock, 4);
        let (r2, _reply2) = request(&clock, 8);
        assert!(r2.claim.abandon(), "the caller of the second left");
        let (processor, open) = gated(timed_tiles(&clock, &[10]));
        let r2 = r2.with_reservation(load.reserve(GpuLane::Demand));
        tx.try_send(r1).unwrap();
        tx.try_send(r2).unwrap();
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        drop(open);
        processed(reply_of(reply1).await).0.unwrap();
        // The worker counts an idle only after it has run its clear, so
        // R3 below can never be taken before it.
        waits_for("the worker goes idle", || {
            load.idles.load(Ordering::SeqCst) == 1
        })
        .await;
        clock.advance(Duration::from_secs(1));
        processed(reply_of(one(&tx, &clock, 12)).await).0.unwrap();
        assert_eq!(load.period.get(), None, "an idle second is no period");
        drop(tx);
        loop_ends(worker).await;
    }

    /// `L` is a sample only for a tile begun with nothing in flight: of two
    /// tiles begun together, the second is not. Tile 4 takes 10 ms alone;
    /// tile 8, begun beside it, finishes 10 ms later (20 ms from its
    /// begin), and that is a period, not a latency.
    /// Catches: the `overlapped` guard missing (L would be 12 ms).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_begun_beside_another_is_no_latency() {
        let ms = Duration::from_millis;
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let ticking = clock.clone();
        let processor = TwoPhase::new().0.on_finish(move |_| {
            ticking.advance(ms(10));
            Ok(())
        });
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        for reply in replies {
            encoded(reply_of(reply).await);
        }
        assert_eq!(load.latency.get(), Some(ms(10)));
        assert_eq!(load.period.get(), Some(ms(10)));
        drop(tx);
        loop_ends(worker).await;
    }

    /// A panic in a `begin` counts the tile out, the tile begun beside it
    /// and every queued request: nothing waits and nothing is in flight.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_begin_that_panics_releases_every_place() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut replies = Vec::new();
        for width in [4, 8, 12] {
            let (req, reply) = reserved(&clock, &load, width);
            tx.try_send(req).unwrap();
            replies.push(reply);
        }
        let processor = TwoPhase::new().0.on_begin(|width| {
            if width == 8 {
                panic!("test: begin asserted");
            }
            Ok(())
        });
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        for reply in replies {
            let _ = reply_of(reply).await;
        }
        loop_ends(worker).await;
        assert_eq!(load.waiting(GpuLane::Demand), 0);
        assert_eq!(load.in_flight(), 0);
    }

    /// A request whose job was cancelled is skipped, counted out, and never
    /// reaches the processor.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_skipped_tile_no_longer_waits() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (req, reply) = GpuEncodeRequest::new(
            RgbaImage::new(4, 4),
            DdsFormat::BC1,
            1,
            file(4, 4, 1),
            clock.now(),
            cancel,
        );
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let processor = FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        assert!(matches!(reply_of(reply).await, GpuEncodeReply::Cancelled));
        assert_eq!(load.waiting(GpuLane::Demand), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(tx);
        loop_ends(worker).await;
    }

    /// A request whose caller left is counted out and never processed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_whose_caller_left_no_longer_waits() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, _reply) = request(&clock, 4);
        assert!(req.claim.abandon());
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let processor = FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let worker = spawn_for_unit(processor, rx, SharedGpuHealth::new(), &clock, &load);
        waits_for("the worker takes the tile", || {
            load.waiting(GpuLane::Demand) == 0
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        drop(tx);
        loop_ends(worker).await;
    }

    /// A demand tile that waited past the deadline is handed back by the
    /// queue-age valve, counted out before its caller hears.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_the_valve_hands_back_no_longer_waits() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = request(&clock, 4);
        clock.advance(LATE);
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        let worker = spawn_for_unit(
            timed_tiles(&clock, &[]),
            rx,
            SharedGpuHealth::new(),
            &clock,
            &load,
        );
        let (image, _) = returned(reply_of(reply).await);
        assert_eq!(image.width(), 4);
        assert_eq!(load.waiting(GpuLane::Demand), 0);
        drop(tx);
        loop_ends(worker).await;
    }

    /// The shutdown drain counts out what it fails.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_failed_at_shutdown_no_longer_waits() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = request(&clock, 4);
        tx.try_send(req.with_reservation(load.reserve(GpuLane::Demand)))
            .unwrap();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        let worker = try_spawn_unit_worker(
            timed_tiles(&clock, &[]),
            rx,
            shutdown,
            SharedGpuHealth::new(),
            RULE,
            clock.shared(),
            UnitWorker {
                load: Arc::clone(&load),
                ..UnitWorker::detached()
            },
        )
        .expect("the OS starts the GPU worker's thread");
        assert!(processed(reply_of(reply).await).0.is_err());
        assert_eq!(load.waiting(GpuLane::Demand), 0);
        loop_ends(worker).await;
    }

    // =========================================================================
    // Awaited, and cancelled before the tile starts (#422)
    // =========================================================================

    /// The worker's decision on a request it took, given its lane, its
    /// job's cancel, its wait in the queue and who has claimed it.
    #[test]
    fn a_taken_request_is_admitted_by_lane_cancel_wait_and_claim() {
        let fresh = RequestClaim::default;
        let left = || {
            let claim = RequestClaim::default();
            assert!(claim.abandon());
            claim
        };
        use Admission::{CallerLeft, HandBack, Skip, Start};
        use GpuLane::{Demand, Prefetch};
        for (lane, cancelled, wait, claim, admission) in [
            (Demand, false, IN_TIME, fresh(), Start),
            (Prefetch, false, IN_TIME, fresh(), Start),
            // The valve: demand only (#421).
            (Demand, false, LATE, fresh(), HandBack),
            (Prefetch, false, LATE, fresh(), Start),
            // A cancelled job is skipped on either lane, waited out or not.
            (Demand, true, IN_TIME, fresh(), Skip),
            (Prefetch, true, LATE, fresh(), Skip),
            (Demand, true, LATE, fresh(), Skip),
            (Prefetch, true, IN_TIME, fresh(), Skip),
            // Its caller left first.
            (Demand, false, IN_TIME, left(), CallerLeft),
            (Prefetch, false, LATE, left(), CallerLeft),
            // Waited out is decided before the claim: handed back, though
            // nobody waits for it.
            (Demand, false, LATE, left(), HandBack),
        ] {
            assert_eq!(
                admit(lane, cancelled, wait, &RULE, &claim),
                admission,
                "{lane:?}, cancelled {cancelled}, waited {wait:?}"
            );
            assert_eq!(claim.is_started(), admission == Start, "{lane:?}");
        }
    }

    /// Whoever claims a queued request first has it: the worker starting
    /// the tile, or the caller leaving on a cancel.
    #[test]
    fn a_request_is_claimed_once_by_the_worker_or_its_caller() {
        let claim = RequestClaim::default();
        assert!(!claim.is_started());
        assert!(claim.start(), "the worker starts a queued tile");
        assert!(claim.is_started());
        assert!(!claim.abandon(), "its caller cannot leave a started tile");
        assert!(!claim.start());

        let claim = RequestClaim::default();
        assert!(claim.abandon(), "a caller leaves a queued tile");
        assert!(!claim.start(), "the worker cannot start a tile left");
        assert!(!claim.is_started());
    }

    /// A channel handle on `clock`, its raw sender (to queue tiles the
    /// handle did not send) and the worker's side.
    fn handle_and_raw(
        clock: &FakeClock,
    ) -> (
        Arc<GpuEncoderChannel>,
        mpsc::Sender<GpuEncodeRequest>,
        mpsc::Receiver<GpuEncodeRequest>,
    ) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let channel = handle(tx.clone()).with_clock(clock.shared());
        (Arc::new(channel), tx, rx)
    }

    /// Yields until `raw`'s channel holds `n` requests: the futures that
    /// send them run on this thread, and each sends on its first poll.
    async fn queued(raw: &mpsc::Sender<GpuEncodeRequest>, n: usize) {
        for _ in 0..10_000 {
            if raw.max_capacity() - raw.capacity() == n {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("{n} requests were never queued");
    }

    /// A job cancelled while its tile waits in the queue: its caller
    /// returns `Cancelled` at once, without waiting for the worker (still
    /// held on a tile), and the worker never starts that tile. It is
    /// counted as cancelled, not as a tile, failure or fallback.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_caller_cancelled_while_queued_leaves_and_the_tile_is_never_started() {
        let clock = FakeClock::new();
        let (channel, raw, rx) = handle_and_raw(&clock);
        let (inner, started) = recording();
        let (processor, open) = gated(inner);
        let busy = one(&raw, &clock, 4);
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        waits_for("the busy tile is taken", || all_taken(&raw)).await;

        let cancel = CancellationToken::new();
        let caller = {
            let (channel, cancel) = (Arc::clone(&channel), cancel.clone());
            tokio::spawn(async move {
                submit_chain(
                    &channel,
                    RgbaImage::new(8, 4),
                    DdsFormat::BC1,
                    1,
                    file(8, 4, 1),
                    cancel,
                )
                .await
            })
        };
        queued(&raw, 1).await;
        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, caller)
            .await
            .expect("the caller leaves while the worker is held")
            .unwrap();
        assert!(matches!(outcome, Ok(TileEnd::Cancelled)), "{outcome:?}");

        drop(open);
        processed(reply_of(busy).await).0.unwrap();
        // A tile behind it shows the worker went past the cancelled one.
        processed(reply_of(one(&raw, &clock, 12)).await).0.unwrap();
        assert_eq!(
            *started.lock().unwrap(),
            [4, 12],
            "the cancelled tile never started"
        );

        let s = channel.stats().take_sample().expect("a busy sample");
        assert_eq!((s.tiles(), s.failed, s.fallback, s.cancelled), (0, 0, 0, 1));
        assert_eq!(s.depth_now, 0, "the caller that left is not counted");
    }

    /// A job cancelled while the GPU encodes its tile: the tile is paid
    /// for, so its caller waits for it and gets it (#385 then caches it).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_caller_cancelled_while_its_tile_is_encoded_waits_for_it() {
        let clock = FakeClock::new();
        let (channel, _raw, rx) = handle_and_raw(&clock);
        let (inner, _) = recording();
        let (processor, open, mut starts) = gated_reporting(inner);
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );

        let cancel = CancellationToken::new();
        let mut caller = Box::pin(submit_chain(
            &channel,
            RgbaImage::new(8, 4),
            DdsFormat::BC1,
            1,
            file(8, 4, 1),
            cancel.clone(),
        ));
        assert!(futures::poll!(&mut caller).is_pending());
        // Inside the processor, held at the gate: the worker claimed the
        // request before it started the tile. Taken off the channel is not
        // enough: a cancel between the take and the claim lets the caller
        // leave first.
        assert_eq!(next_start(&mut starts).await, 8);
        cancel.cancel();
        assert!(
            futures::poll!(&mut caller).is_pending(),
            "a started tile is waited for"
        );

        drop(open);
        let outcome = tokio::time::timeout(GUARD, caller)
            .await
            .expect("the tile is answered");
        assert_eq!(compressed(outcome).unwrap().len(), file_len_of(8));
    }

    /// A job already cancelled is never sent; one cancelled while the
    /// channel is full leaves its send, and the request goes with it.
    #[tokio::test]
    async fn a_cancelled_caller_sends_nothing() {
        let clock = FakeClock::new();
        let (tx, mut rx) = mpsc::channel(1);
        let channel = handle(tx.clone()).with_clock(clock.shared());
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = submit_chain(
            &channel,
            RgbaImage::new(4, 4),
            DdsFormat::BC1,
            1,
            file(4, 4, 1),
            cancel,
        )
        .await;
        assert!(matches!(outcome, Ok(TileEnd::Cancelled)), "{outcome:?}");
        assert!(rx.try_recv().is_err(), "nothing was sent");

        let _full = one(&tx, &clock, 4);
        let cancel = CancellationToken::new();
        let mut caller = Box::pin(submit_chain(
            &channel,
            RgbaImage::new(8, 4),
            DdsFormat::BC1,
            1,
            file(8, 4, 1),
            cancel.clone(),
        ));
        assert!(
            futures::poll!(&mut caller).is_pending(),
            "waiting for a slot"
        );
        cancel.cancel();
        assert!(matches!(caller.await, Ok(TileEnd::Cancelled)));
        assert_eq!(rx.try_recv().unwrap().image.width(), 4);
        assert!(
            rx.try_recv().is_err(),
            "the cancelled request never arrived"
        );
        assert_eq!(channel.stats().take_sample().unwrap().cancelled, 2);
    }

    /// The worker skips a request whose job was cancelled before it took
    /// it, answering `Cancelled` without starting the tile, and goes on.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_worker_skips_a_request_whose_job_was_cancelled() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let (skipped, skipped_reply) = GpuEncodeRequest::new(
            RgbaImage::new(4, 4),
            DdsFormat::BC1,
            1,
            file(4, 4, 1),
            clock.now(),
            cancel.clone(),
        );
        cancel.cancel();
        tx.try_send(skipped).unwrap();
        let next = one(&tx, &clock, 8);
        let (processor, started) = recording();
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );

        assert!(matches!(
            reply_of(skipped_reply).await,
            GpuEncodeReply::Cancelled
        ));
        processed(reply_of(next).await).0.unwrap();
        assert_eq!(*started.lock().unwrap(), [8]);
    }

    /// An image handed back to a job already cancelled is not encoded on
    /// the CPU (its caller is told `Cancelled`), so the channel
    /// answers `Cancelled` and counts it as cancelled, not as a fallback:
    /// whether the worker handed it back, or the GPU had failed before the
    /// send.
    #[tokio::test]
    async fn an_image_handed_back_to_a_cancelled_job_counts_as_cancelled() {
        let clock = FakeClock::new();
        let (tx, mut rx) = mpsc::channel(CHANNEL_CAPACITY);
        let channel = handle(tx).with_clock(clock.shared());
        let cancel = CancellationToken::new();
        let mut caller = Box::pin(submit_chain(
            &channel,
            RgbaImage::new(8, 4),
            DdsFormat::BC1,
            1,
            file(8, 4, 1),
            cancel.clone(),
        ));
        assert!(futures::poll!(&mut caller).is_pending(), "sent");
        // The worker hands it back, and the job is cancelled before its
        // caller reads the reply.
        let request = rx.try_recv().expect("the request was sent");
        request.answer_as_worker(|image, _| GpuEncodeReply::Returned {
            image,
            reason: "a GPU tile ahead of it missed its deadline".to_string(),
        });
        cancel.cancel();
        let outcome = caller.await;
        assert!(matches!(outcome, Ok(TileEnd::Cancelled)), "{outcome:?}");

        // The GPU failed: nothing is sent, and the job is cancelled.
        channel.health().fail("device lost");
        let outcome = submit_chain(
            &channel,
            RgbaImage::new(8, 4),
            DdsFormat::BC1,
            1,
            file(8, 4, 1),
            cancel,
        )
        .await;
        assert!(matches!(outcome, Ok(TileEnd::Cancelled)), "{outcome:?}");
        assert!(rx.try_recv().is_err(), "never sent");

        let s = channel.stats().take_sample().expect("a busy sample");
        assert_eq!((s.fallback, s.cancelled), (0, 2));
    }

    /// The acceptance test of #422: an encode waiting on the worker
    /// occupies no blocking-pool thread. The runtime's one blocking thread
    /// is held for the whole test, the worker runs on a thread of its own,
    /// and a burst of tiles sent through the channel's one operation is
    /// answered all the same. Waited for on blocking threads, as before
    /// #422, none of them could start.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn an_encode_waiting_on_the_gpu_occupies_no_blocking_thread() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let (processor, started) = recording();
        let worker = {
            let (health, clock) = (health.clone(), clock.clone());
            std::thread::spawn(move || run_worker_loop_here(processor, rx, health, &clock))
        };
        let channel = Arc::new(
            GpuEncoderChannel::new(tx, health, CancellationToken::new()).with_clock(clock.shared()),
        );

        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        runtime.block_on(async {
            let held = tokio::task::spawn_blocking(move || hold_rx.recv());
            let burst: Vec<_> = (1..=6)
                .map(|i| {
                    let channel = Arc::clone(&channel);
                    tokio::spawn(async move {
                        submit_chain(
                            &channel,
                            RgbaImage::new(4 * i, 4),
                            DdsFormat::BC1,
                            1,
                            file(4 * i, 4, 1),
                            CancellationToken::new(),
                        )
                        .await
                    })
                })
                .collect();
            for (i, encode) in (1..=6).zip(burst) {
                let outcome = tokio::time::timeout(GUARD, encode)
                    .await
                    .expect("answered with no blocking thread free")
                    .unwrap();
                let dds = compressed(outcome).expect("the tile is encoded");
                assert_eq!(dds.len(), file_len_of(4 * i));
            }
            hold_tx.send(()).unwrap();
            held.await.unwrap().unwrap();
        });
        assert_eq!(started.lock().unwrap().len(), 6);
        drop(channel);
        worker.join().unwrap();
    }

    // =========================================================================
    // The worker's thread, idle wait and output in place (#423)
    // =========================================================================

    /// What wakes an idle worker, given the channels' state: a request
    /// (demand first when both hold one), the shutdown or the GPU's failure.
    /// (A lane whose last sender goes while it waits wakes it too; that is
    /// the loop's end, in `the_loop_ends_only_when_both_lanes_are_closed`.)
    #[test]
    fn an_idle_worker_wakes_for_a_request_a_shutdown_or_a_failure() {
        use super::inner::{wait_for_work, Woken};
        let woken_lane = |woken: Woken| match woken {
            Woken::Request(lane, request) => Some((lane, request.image.width())),
            Woken::Signal => None,
        };
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());

        let (demand_tx, prefetch_tx, mut queues) = lanes();
        let _ = one(&prefetch_tx, &clock, 8);
        let woken = wait_for_work(&mut queues, &shutdown, &health, &mut None, NOTHING);
        assert_eq!(woken_lane(woken), Some((GpuLane::Prefetch, 8)));
        let _ = one(&prefetch_tx, &clock, 8);
        let _ = one(&demand_tx, &clock, 4);
        let woken = wait_for_work(&mut queues, &shutdown, &health, &mut None, NOTHING);
        assert_eq!(
            woken_lane(woken),
            Some((GpuLane::Demand, 4)),
            "a tie: demand"
        );

        let (_demand_tx, _prefetch_tx, mut queues) = lanes();
        let failed = SharedGpuHealth::new();
        failed.fail("device lost");
        let woken = wait_for_work(&mut queues, &shutdown, &failed, &mut None, NOTHING);
        assert!(woken_lane(woken).is_none());
        let stopped = CancellationToken::new();
        stopped.cancel();
        let woken = wait_for_work(&mut queues, &stopped, &health, &mut None, NOTHING);
        assert!(woken_lane(woken).is_none());
    }

    /// What the slots say with no demand tile coming and no void request.
    const NOTHING: LaneState = LaneState {
        demand_coming: false,
        prefetch_void: false,
    };

    /// What the worker reads of its upload slots.
    type SlotLanes = Option<tokio::sync::watch::Receiver<LaneState>>;

    /// Two published slots, and what the worker reads of them.
    fn slots_and_coming() -> (Arc<crate::dds::gpu_upload::UploadSlots>, SlotLanes) {
        use crate::dds::gpu_upload::test_slots::VecTarget;
        let slots = crate::dds::gpu_upload::UploadSlots::new(2);
        for index in 0..2 {
            slots.publish(index, Arc::new(VecTarget::default()));
        }
        let lanes = Some(slots.lanes());
        (slots, lanes)
    }

    /// A slot of `slots` claimed at once for `lane`.
    fn slot_now(
        slots: &Arc<crate::dds::gpu_upload::UploadSlots>,
        lane: GpuLane,
    ) -> crate::dds::gpu_upload::SlotClaim {
        slot_at(slots, lane, Instant::now())
    }

    /// A free slot of `slots`, claimed for `lane` at once, asked for at
    /// `at`: a test's fake clock, when the claim's wait is judged on it.
    fn slot_at(
        slots: &Arc<crate::dds::gpu_upload::UploadSlots>,
        lane: GpuLane,
        at: Instant,
    ) -> crate::dds::gpu_upload::SlotClaim {
        futures::FutureExt::now_or_never(slots.claim(lane, at))
            .expect("a slot is free")
            .expect("the slots are open")
    }

    /// The worker's look at what its slots say, as `Serving::look` takes
    /// it: read, and marked seen.
    fn look(lanes: &mut SlotLanes) -> LaneState {
        *lanes.as_mut().expect("slots").borrow_and_update()
    }

    /// While a demand tile is coming the idle worker does not take the
    /// prefetch request that is queued: it waits, the request stays in its
    /// channel, and the demand tile no longer coming (its claim dropped
    /// unsent) wakes it to look again. Catches: the written prefetch tile
    /// begun ahead of the demand tile, and a worker never woken when the
    /// demand tile does not come (the prefetch tile would wait for good).
    #[test]
    fn a_held_prefetch_request_stays_queued_until_the_demand_tile_stops_coming() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let claim = slot_now(&slots, GpuLane::Demand);
        let (_demand_tx, prefetch_tx, mut queues) = lanes();
        let _held = one(&prefetch_tx, &clock, 8);
        let seen = look(&mut coming);
        assert!(seen.demand_coming);
        {
            let mut wake = Box::pin(next_wake(
                &mut queues,
                &shutdown,
                &health,
                &mut coming,
                seen,
            ));
            assert!(
                (&mut wake).now_or_never().is_none(),
                "the prefetch request is held and the worker waits"
            );
            drop(claim);
            assert!(
                matches!(wake.now_or_never(), Some(Woken::Signal)),
                "woken to look again"
            );
        }
        assert_eq!(queues.prefetch.len(), 1, "still queued");
        assert_eq!(look(&mut coming), NOTHING);
    }

    /// The lost wake-up: the demand tile stops coming after the worker
    /// looked and before it waits. The wait sees the change at once.
    #[test]
    fn a_change_between_the_workers_look_and_its_wait_is_not_lost() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let claim = slot_now(&slots, GpuLane::Demand);
        let (_demand_tx, prefetch_tx, mut queues) = lanes();
        let _held = one(&prefetch_tx, &clock, 8);
        let seen = look(&mut coming);
        assert!(seen.demand_coming);
        drop(claim);
        let woken = next_wake(&mut queues, &shutdown, &health, &mut coming, seen).now_or_never();
        assert!(matches!(woken, Some(Woken::Signal)), "seen at once");
        assert_eq!(queues.prefetch.len(), 1);
    }

    /// A worker holding a prefetch request is woken by the demand request
    /// it holds it for, and takes that one.
    #[test]
    fn a_demand_request_wakes_a_worker_holding_a_prefetch_request() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let _claim = slot_now(&slots, GpuLane::Demand);
        let (demand_tx, prefetch_tx, mut queues) = lanes();
        let _held = one(&prefetch_tx, &clock, 8);
        let seen = look(&mut coming);
        assert!(seen.demand_coming);
        let mut wake = Box::pin(next_wake(
            &mut queues,
            &shutdown,
            &health,
            &mut coming,
            seen,
        ));
        assert!((&mut wake).now_or_never().is_none());
        let _demand = one(&demand_tx, &clock, 4);
        match wake.now_or_never() {
            Some(Woken::Request(lane, request)) => {
                assert_eq!((lane, request.image.width()), (GpuLane::Demand, 4));
            }
            _ => panic!("expected the demand request"),
        }
    }

    /// A worker waiting with nothing queued looks again when a demand tile
    /// starts coming, so a prefetch request that arrives after it is held.
    /// Catches: a prefetch request taken on an answer read before the
    /// demand caller claimed its slot.
    #[test]
    fn an_idle_worker_looks_again_when_a_demand_tile_starts_coming() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let (_demand_tx, _prefetch_tx, mut queues) = lanes();
        assert_eq!(look(&mut coming), NOTHING);
        let mut wake = Box::pin(next_wake(
            &mut queues,
            &shutdown,
            &health,
            &mut coming,
            NOTHING,
        ));
        assert!((&mut wake).now_or_never().is_none());
        let _claim = slot_now(&slots, GpuLane::Demand);
        assert!(matches!(wake.now_or_never(), Some(Woken::Signal)));
    }

    /// Slots that are gone wake the worker once and are then forgotten: a
    /// receiver that only errs would otherwise wake it in a loop.
    #[test]
    fn slots_that_are_gone_wake_the_worker_once() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let (_demand_tx, _prefetch_tx, mut queues) = lanes();
        drop(slots);
        let woken = next_wake(&mut queues, &shutdown, &health, &mut coming, NOTHING).now_or_never();
        assert!(matches!(woken, Some(Woken::Signal)));
        assert!(coming.is_none(), "forgotten");
        let woken = next_wake(&mut queues, &shutdown, &health, &mut coming, NOTHING).now_or_never();
        assert!(woken.is_none(), "nothing wakes it now");
    }

    /// Whether the waiting worker reads the prefetch channel agrees with
    /// the lane rule: held while a demand tile is coming, not once the
    /// demand channel is closed, and always for a void request. Catches: a
    /// prefetch request left unread behind a demand claim whose channel is
    /// gone, which `next_take` would take.
    #[test]
    fn the_wait_reads_the_prefetch_channel_as_the_lane_rule_takes_from_it() {
        use super::inner::reads_prefetch;
        use QueueState::{Closed, Empty, Ready};
        for coming in [false, true] {
            for (demand, open) in [(Empty, true), (Closed, false)] {
                let look = LaneState {
                    demand_coming: coming,
                    prefetch_void: false,
                };
                let takes = next_take(demand, Ready, coming) == NextTake::Take(GpuLane::Prefetch);
                assert_eq!(
                    reads_prefetch(look, open),
                    takes,
                    "coming {coming}, demand {demand:?}"
                );
            }
        }
        let void = LaneState {
            demand_coming: true,
            prefetch_void: true,
        };
        assert!(reads_prefetch(void, true), "a void request is taken");
    }

    /// With the demand channel closed nothing can come through it, so a
    /// demand claim still alive holds no prefetch request back in the wait
    /// either.
    #[test]
    fn a_closed_demand_channel_holds_no_prefetch_request_in_the_wait() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (slots, mut coming) = slots_and_coming();
        let _claim = slot_now(&slots, GpuLane::Demand);
        let (demand_tx, prefetch_tx, mut queues) = lanes();
        drop(demand_tx);
        let _queued = one(&prefetch_tx, &clock, 8);
        let seen = look(&mut coming);
        assert!(seen.demand_coming);
        match next_wake(&mut queues, &shutdown, &health, &mut coming, seen).now_or_never() {
            Some(Woken::Request(lane, request)) => {
                assert_eq!((lane, request.image.width()), (GpuLane::Prefetch, 8));
            }
            _ => panic!("expected the prefetch request"),
        }
    }

    /// A void request still on its way to the channel is read when it
    /// arrives, even while a demand tile is coming: it is taken to be
    /// answered, not begun.
    #[test]
    fn a_void_request_is_read_while_a_demand_tile_is_coming() {
        use super::inner::{next_wake, Woken};
        use futures::FutureExt;
        let clock = FakeClock::new();
        let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
        let (_demand_tx, prefetch_tx, mut queues) = lanes();
        let seen = LaneState {
            demand_coming: true,
            prefetch_void: true,
        };
        let mut no_slots = None;
        let mut wake = Box::pin(next_wake(
            &mut queues,
            &shutdown,
            &health,
            &mut no_slots,
            seen,
        ));
        assert!((&mut wake).now_or_never().is_none());
        let _void = one(&prefetch_tx, &clock, 8);
        assert!(matches!(
            wake.now_or_never(),
            Some(Woken::Request(GpuLane::Prefetch, _))
        ));
    }

    /// Given both lanes closed, an idle worker does not wait: every sender
    /// went between its look at the queues and its wait, and nothing would
    /// ever wake it but a shutdown or a failure. It returns at once, and
    /// the loop sees both channels closed and ends.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn an_idle_worker_with_both_lanes_closed_does_not_wait() {
        use super::inner::{wait_for_work, Woken};
        let (demand_tx, prefetch_tx, mut queues) = lanes();
        drop((demand_tx, prefetch_tx));
        // On a thread of its own, so a regression fails within the guard
        // rather than hang the run.
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let woken = wait_for_work(
                &mut queues,
                &CancellationToken::new(),
                &SharedGpuHealth::new(),
                &mut None,
                NOTHING,
            );
            let _ = done_tx.send(matches!(woken, Woken::Signal));
        });
        assert_eq!(
            done.recv_timeout(GUARD),
            Ok(true),
            "woken at once, with no request"
        );
    }

    /// The worker blocks while idle and is woken by what it waits for: a
    /// request sent to an idle worker is answered, and a shutdown ends an
    /// idle worker. (Nothing measures the wake-up: there is no poll
    /// interval left to measure.)
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn an_idle_worker_answers_a_request_and_ends_on_a_shutdown() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (processor, started) = recording();
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            processor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );

        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        assert_eq!(*started.lock().unwrap(), [4]);
        shutdown.cancel();
        loop_ends(handle).await;
    }

    /// The worker runs on a thread of its own, named for `top` and
    /// profilers, not on the runtime's blocking pool.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_worker_runs_on_its_named_thread() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let name = Arc::new(std::sync::Mutex::new(None));
        let seen = Arc::clone(&name);
        let _worker = spawn_with(
            FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
                *seen.lock().unwrap() = std::thread::current().name().map(str::to_string);
                Ok(())
            }),
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        assert_eq!(name.lock().unwrap().as_deref(), Some(WORKER_THREAD));
    }

    /// Stopping the worker through its handle, as the service's shutdown
    /// does, finishes the tile in progress, fails the queue and ends the
    /// worker: within one tile, and never before it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn stopping_the_worker_ends_it_after_the_tile_in_progress() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (inner, started) = recording();
        let (processor, open) = gated(inner);
        let busy = one(&tx, &clock, 4);
        let mut handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        waits_for("the tile is taken", || all_taken(&tx)).await;
        let queued = one(&tx, &clock, 8);

        {
            let mut stopping = Box::pin(handle.stop(GUARD));
            assert!(
                futures::poll!(&mut stopping).is_pending(),
                "the tile in progress is finished first"
            );
            open.send(()).unwrap();
            stopping
                .await
                .expect("ended within the guard")
                .expect("the loop never panics");
        }
        assert!(handle.is_finished());
        processed(reply_of(busy).await).0.unwrap();
        let (result, _) = processed(reply_of(queued).await);
        assert_eq!(
            error_text(&result),
            "Compression failed: GPU worker shut down"
        );
        assert_eq!(*started.lock().unwrap(), [4]);
    }

    /// A stop that runs out of time while the tile in progress is held says
    /// so (None) and leaves the worker running: nothing aborts it (#447).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_stop_past_its_deadline_reports_the_worker_still_running() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (inner, _started) = recording();
        let (processor, open) = gated(inner);
        let busy = one(&tx, &clock, 4);
        let mut handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        waits_for("the tile is taken", || all_taken(&tx)).await;

        assert!(handle.stop(Duration::from_millis(50)).await.is_none());
        assert!(!handle.is_finished());

        open.send(()).unwrap();
        assert!(handle.stop(GUARD).await.is_some());
        processed(reply_of(busy).await).0.unwrap();
    }

    /// The blocking stop, as the service's `Drop` uses it: an idle worker
    /// ends; a second wait finds it ended.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn a_blocking_stop_ends_an_idle_worker() {
        let (_tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (processor, _) = recording();
        let mut handle = spawn_tile_worker(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            RULE,
        );
        let ended = handle.stop_blocking(GUARD);
        assert!(matches!(ended, Some(Ok(()))), "ended within the guard");
        assert!(handle.is_finished());
        assert!(matches!(handle.wait_blocking(Duration::ZERO), Some(Ok(()))));
    }

    /// The payload in place (#423): the file allocated at its exact size
    /// goes to the worker with the request, the processor writes the chain
    /// into it after the header, and the same allocation comes back as the
    /// tile: no spare capacity, and no copy after the processor's.
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn the_chain_is_written_into_the_encoders_file_in_place() {
        /// Writes its byte across the payload, once, and records where.
        struct Fills(Arc<std::sync::Mutex<Vec<(usize, usize)>>>);
        impl TileProcessor for Fills {
            fn process(
                &mut self,
                _image: RgbaImage,
                _format: DdsFormat,
                _levels: usize,
                _deadline: Instant,
                _timing: &mut GpuTileTiming,
                payload: &mut [u8],
            ) -> Result<(), DdsError> {
                payload.fill(0x5A);
                self.0
                    .lock()
                    .unwrap()
                    .push((payload.as_ptr() as usize, payload.len()));
                Ok(())
            }
        }
        let clock = FakeClock::new();
        let writes = Arc::default();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let worker = std::thread::spawn({
            let (processor, clock) = (Fills(Arc::clone(&writes)), clock.clone());
            move || run_worker_loop_here(processor, rx, SharedGpuHealth::new(), &clock)
        });
        let channel = Arc::new(handle(tx).with_clock(clock.shared()));

        let dds = compressed(compress_chain(
            &channel,
            varied(64, 64),
            DdsFormat::BC1,
            7,
            file(64, 64, 7),
        ))
        .unwrap();

        let header_len = crate::dds::layout::HEADER_LEN;
        let expected = crate::dds::layout::file_len(64, 64, 7, DdsFormat::BC1);
        assert_eq!((dds.len(), dds.capacity()), (expected, expected));
        assert!(dds[..header_len] == ispc_encode(varied(64, 64))[..header_len]);
        assert!(dds[header_len..].iter().all(|&b| b == 0x5A));
        let payload_at = dds.as_ptr() as usize + header_len;
        assert_eq!(
            *writes.lock().unwrap(),
            [(payload_at, expected - header_len)],
            "one write, into the returned file"
        );
        drop(channel);
        worker.join().unwrap();
    }

    /// The processor is given the deadline: the rule's deadline from when
    /// the worker took the tile, whatever the tile waited in the queue.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_processor_is_given_the_deadline_from_when_its_tile_starts() {
        struct Deadlines(FakeClock, std::sync::mpsc::Sender<Duration>);
        impl TileProcessor for Deadlines {
            fn process(
                &mut self,
                _image: RgbaImage,
                _format: DdsFormat,
                _levels: usize,
                deadline: Instant,
                _timing: &mut GpuTileTiming,
                _payload: &mut [u8],
            ) -> Result<(), DdsError> {
                self.1.send(deadline - self.0.now()).unwrap();
                self.0.advance(Duration::from_millis(500));
                Ok(())
            }
        }
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let (left_tx, left_rx) = std::sync::mpsc::channel();
        let _worker = spawn_with(
            Deadlines(clock.clone(), left_tx),
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        let mut waits = Vec::new();
        for reply in replies {
            waits.push(processed(reply_of(reply).await).1.queue_wait);
        }
        assert_eq!(waits, [Duration::ZERO, Duration::from_millis(500)]);
        let left: Vec<_> = left_rx.try_iter().collect();
        assert_eq!(
            left,
            [TILE_DEADLINE, TILE_DEADLINE],
            "the whole deadline at the start of each call"
        );
    }

    // =========================================================================
    // The hung-GPU rule in the loop (#420)
    // =========================================================================

    /// A tile past its deadline is answered, and the requests queued behind
    /// it come back at once with their images rather than wait for the next
    /// tile: no caller waits longer than that one tile. One miss does not
    /// fail the GPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_missed_deadline_hands_the_queue_back_without_failing_the_gpu() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12, 16, 20]);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let _worker = spawn_with(
            taking(&clock, LATE, &calls),
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        let mut replies = replies.into_iter();
        let (first, timing) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            first.unwrap().len(),
            file_len_of(4),
            "the slow tile is still answered"
        );
        assert_eq!(timing.process, LATE);
        for (reply, width) in replies.zip([8, 12, 16, 20]) {
            let (image, reason) = returned(reply_of(reply).await);
            assert_eq!(image.width(), width);
            assert_eq!(reason, "a GPU tile ahead of it missed its deadline");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "only the slow tile ran");
        assert_eq!(clock.advanced(), LATE, "every caller waited one tile");
        assert_eq!(
            health.health(),
            GpuHealth::Healthy,
            "one miss is not a hang"
        );
        assert!(!tx.is_closed(), "the worker keeps running");
    }

    /// `misses` tiles in a row past the deadline fail the GPU: the worker
    /// hands back its queue, closes the channel and ends, and the channel
    /// hands every later image back without sending it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn misses_in_a_row_fail_the_gpu_and_hand_the_queue_back() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let (processor, open) = gated(taking(&clock, LATE, &calls));
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        // Two misses, one tile at a time: each is answered.
        for width in [4, 8] {
            open.send(()).unwrap();
            processed(reply_of(one(&tx, &clock, width)).await)
                .0
                .unwrap();
            assert!(!health.is_failed());
        }
        // The third, with two more queued behind it before it ends.
        let mut replies = queue(&tx, &clock, &[12, 16, 20]).into_iter();
        open.send(()).unwrap();
        processed(reply_of(replies.next().unwrap()).await)
            .0
            .unwrap();
        let reason = "3 tiles in a row missed the GPU's 2000 ms deadline";
        for (reply, width) in replies.zip([16, 20]) {
            let (image, why) = returned(reply_of(reply).await);
            assert_eq!((image.width(), why.as_str()), (width, reason));
        }
        loop_ends(handle).await;
        assert_eq!(health.failure(), Some(reason));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        let channel = Arc::new(
            GpuEncoderChannel::new(tx, health, CancellationToken::new()).with_clock(clock.shared()),
        );
        let (image, why) = returned_by(&channel, 24);
        assert_eq!((image.width(), why.as_str()), (24, reason));
        assert_eq!(calls.load(Ordering::SeqCst), 3, "never sent");
    }

    /// A processor that fails every tile at once, as on a device whose
    /// submissions are refused.
    fn refusing(calls: &Arc<AtomicUsize>) -> impl TileProcessor {
        let seen = Arc::clone(calls);
        FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            let n = seen.fetch_add(1, Ordering::SeqCst);
            Err(DdsError::CompressionFailed(format!(
                "GPU poll failed: submission {n} refused"
            )))
        })
    }

    /// Tiles that fail in time are judged too: a destroyed device fails
    /// each tile at once, with no panic and no hang (seen on hardware with
    /// `Device::destroy`). The third fails the GPU with the last error, and
    /// the queue behind it comes back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn failed_tiles_in_a_row_fail_the_gpu_and_hand_the_queue_back() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let (processor, open) = gated(refusing(&calls));
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        for width in [4, 8] {
            open.send(()).unwrap();
            let (result, _) = processed(reply_of(one(&tx, &clock, width)).await);
            assert!(result.is_err());
            assert!(!health.is_failed(), "two failures are not a lost GPU");
        }
        // The third, with one more queued behind it before it ends.
        let mut replies = queue(&tx, &clock, &[12, 16]).into_iter();
        open.send(()).unwrap();
        let (result, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            error_text(&result),
            "Compression failed: GPU poll failed: submission 2 refused"
        );
        let reason = "3 tiles in a row failed on the GPU, the last with: \
                      Compression failed: GPU poll failed: submission 2 refused";
        let (image, why) = returned(reply_of(replies.next().unwrap()).await);
        assert_eq!((image.width(), why.as_str()), (16, reason));
        loop_ends(handle).await;
        assert_eq!(health.failure(), Some(reason));
    }

    // =========================================================================
    // The queue-age valve in the loop (#420)
    // =========================================================================

    /// A GPU slower than the deadline over the queue depth but never late:
    /// without the valve the k-th caller of a full queue waits k tiles.
    /// Twelve requests sent together, each tile `TILE` on the fake clock:
    /// the tile taken at 2000 ms (not past the deadline) is the last on the
    /// GPU; at 2500 ms every one left has waited past it and comes back
    /// with its own image. No caller waited longer than the deadline plus
    /// one tile, and the GPU stays healthy.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn no_caller_waits_longer_than_the_deadline_plus_one_tile() {
        const TILE: Duration = Duration::from_millis(500);
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let widths: Vec<u32> = (1..=12).map(|i| 4 * i).collect();
        let replies = queue(&tx, &clock, &widths);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let _worker = spawn_with(
            taking(&clock, TILE, &calls),
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );

        let (mut waits, mut back) = (Vec::new(), Vec::new());
        for (reply, width) in replies.into_iter().zip(widths) {
            match reply_of(reply).await {
                GpuEncodeReply::Processed { result, timing } => {
                    result.unwrap();
                    waits.push(timing.queue_wait);
                }
                GpuEncodeReply::Returned { image, reason } => {
                    assert_eq!(image.width(), width, "each caller gets its own image");
                    back.push(reason);
                }
                GpuEncodeReply::Cancelled => panic!("nothing was cancelled"),
                GpuEncodeReply::Yielded(_) => panic!("nothing was yielded"),
            }
        }
        assert_eq!(
            waits,
            (0..5).map(|i| TILE * i).collect::<Vec<_>>(),
            "the tiles taken by the deadline ran"
        );
        assert_eq!(
            back,
            vec!["waited 2500 ms in the queue, past the GPU's 2000 ms deadline"; 7]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 5, "the rest never ran");
        assert_eq!(
            clock.advanced(),
            TILE_DEADLINE + TILE,
            "the last caller was answered at the deadline plus one tile"
        );
        assert_eq!(health.health(), GpuHealth::Healthy, "no tile was late");
    }

    /// A request handed back for its wait never reaches the processor and
    /// is not a miss: it neither counts towards the misses in a row nor
    /// clears them.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_request_handed_back_for_its_wait_is_not_a_miss() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let handle = spawn_with(
            taking(&clock, LATE, &calls),
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        let stale = |width| one_after(&tx, &clock, width, LATE);

        // Late, waited out, late: two misses, not three.
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        let (image, reason) = returned(reply_of(stale(16)).await);
        assert_eq!(image.width(), 16, "its own image comes back");
        assert_eq!(
            reason,
            "waited 2001 ms in the queue, past the GPU's 2000 ms deadline"
        );
        processed(reply_of(one(&tx, &clock, 8)).await).0.unwrap();
        assert_eq!(health.health(), GpuHealth::Healthy, "a wait is not a miss");
        // Waited out, then a third late tile: the misses were not cleared.
        returned(reply_of(stale(20)).await);
        processed(reply_of(one(&tx, &clock, 12)).await).0.unwrap();
        loop_ends(handle).await;
        assert!(health.is_failed(), "nor does a wait clear the misses");
        assert_eq!(calls.load(Ordering::SeqCst), 3, "only the late tiles ran");
    }

    // =========================================================================
    // What the loop does with its processor at the end (#420)
    // =========================================================================

    /// A processor that reports when its drop starts, then holds the drop
    /// until released, as dropping a hung GPU's queue would hold it
    /// forever. The release is also given when its sender is dropped, so a
    /// failing test never leaves the drop held.
    struct DropProbe<P> {
        inner: P,
        started: std::sync::mpsc::Sender<()>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl<P: TileProcessor> TileProcessor for DropProbe<P> {
        fn process(
            &mut self,
            image: RgbaImage,
            format: DdsFormat,
            levels: usize,
            deadline: Instant,
            timing: &mut GpuTileTiming,
            payload: &mut [u8],
        ) -> Result<(), DdsError> {
            self.inner
                .process(image, format, levels, deadline, timing, payload)
        }

        fn kernels(&self) -> Vec<Bc1Kernel> {
            self.inner.kernels()
        }

        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            self.inner.use_kernel(kernel);
        }
    }

    impl<P> Drop for DropProbe<P> {
        fn drop(&mut self) {
            let _ = self.started.send(());
            let _ = self.release.recv();
        }
    }

    /// The probe's two ends, for the test.
    struct Probe {
        started: std::sync::mpsc::Receiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    impl Probe {
        /// Whether the processor's drop has started.
        fn dropped(&self) -> bool {
            self.started.try_recv().is_ok()
        }
    }

    /// `inner` in a probe whose drop holds until the test releases it.
    fn held<P: TileProcessor>(inner: P) -> (DropProbe<P>, Probe) {
        let (started_tx, started) = std::sync::mpsc::channel();
        let (release, release_rx) = std::sync::mpsc::channel();
        let probe = DropProbe {
            inner,
            started: started_tx,
            release: release_rx,
        };
        (probe, Probe { started, release })
    }

    /// `inner` in a probe whose drop is released in advance.
    fn released<P: TileProcessor>(inner: P) -> (DropProbe<P>, Probe) {
        let (probe, ends) = held(inner);
        ends.release.send(()).unwrap();
        (probe, ends)
    }

    /// A GPU failed by late tiles is a GPU that may never finish its work,
    /// and wgpu's `Queue` drop waits for it with no timeout: the worker
    /// leaves the processor undropped, and its loop ends. A loop that
    /// dropped it would be held in the drop until the guard fails it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_gpu_failed_by_late_tiles_is_left_undropped() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let calls = Arc::new(AtomicUsize::new(0));
        let (processor, probe) = held(taking(&clock, LATE, &calls));
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        // One at a time: a late tile hands back the queue behind it.
        for width in [4, 8, 12] {
            reply_of(one(&tx, &clock, width)).await;
        }
        assert!(health.is_failed());
        loop_ends(handle).await;
        assert!(!probe.dropped(), "the processor was not dropped");
    }

    /// The same after a panic: nothing is known of the device it left.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_processor_that_panicked_is_left_undropped() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let reply = one(&tx, &clock, 4);
        let (processor, probe) = held(FnProcessor(
            |_: RgbaImage, _: &mut GpuTileTiming| -> Result<(), DdsError> { panic!("device lost") },
        ));
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        reply_of(reply).await;
        loop_ends(handle).await;
        assert!(!probe.dropped(), "the processor was not dropped");
    }

    /// Every other end releases the GPU: a shutdown, a closed channel, a
    /// device lost (its queue's drop returns at once), and tiles that fail
    /// in time (a destroyed device).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn every_other_end_drops_the_processor() {
        let clock = FakeClock::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let ok = || taking(&clock, Duration::ZERO, &calls);

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (processor, probe) = released(ok());
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            processor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );
        shutdown.cancel();
        loop_ends(handle).await;
        assert!(probe.dropped(), "shutdown");
        drop(tx);

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (processor, probe) = released(ok());
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        drop(tx);
        loop_ends(handle).await;
        assert!(probe.dropped(), "closed channel");

        let (_tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (processor, probe) = released(ok());
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        device_lost(&health, wgpu::DeviceLostReason::Unknown, "driver reset");
        loop_ends(handle).await;
        assert!(probe.dropped(), "device lost");

        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let (processor, probe) = released(refusing(&calls));
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        for reply in replies {
            reply_of(reply).await;
        }
        loop_ends(handle).await;
        assert!(health.is_failed());
        assert!(probe.dropped(), "tiles failed in time");
    }

    // =========================================================================
    // The channel handle
    // =========================================================================

    #[test]
    fn test_channel_capacity_constant() {
        assert_eq!(CHANNEL_CAPACITY, 32);
    }

    fn handle(tx: mpsc::Sender<GpuEncodeRequest>) -> GpuEncoderChannel {
        GpuEncoderChannel::new(tx, SharedGpuHealth::new(), CancellationToken::new())
    }

    #[test]
    fn test_gpu_encoder_channel_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<GpuEncoderChannel>();
    }

    /// Encodes one `width` x 4 image through `channel`, expecting it handed
    /// back at once: the GPU failed or its worker is gone, so nothing is
    /// waited for.
    fn returned_by(channel: &Arc<GpuEncoderChannel>, width: u32) -> (RgbaImage, String) {
        let outcome = futures::FutureExt::now_or_never(submit_chain(
            channel,
            RgbaImage::new(width, 4),
            DdsFormat::BC1,
            1,
            file(width, 4, 1),
            CancellationToken::new(),
        ))
        .expect("answered at once, nothing sent");
        match outcome {
            Ok(TileEnd::Cpu {
                image,
                why: CpuWhy::HandedBack(reason),
            }) => (image, reason),
            other => panic!("expected the image back, got {other:?}"),
        }
    }

    /// The worker is gone (its receiver dropped) while nobody shut it down:
    /// it stopped unexpectedly (a panic outside the loop's `catch_unwind`).
    /// The send error returns the request and the image comes back to the
    /// caller (#420), and the GPU is failed, so the Status pane stops
    /// showing it and no later tile is sent.
    #[tokio::test]
    async fn a_send_refused_while_not_shutting_down_fails_the_gpu() {
        let (tx, rx) = mpsc::channel::<GpuEncodeRequest>(CHANNEL_CAPACITY);
        let channel = Arc::new(handle(tx));
        drop(rx);

        let (image, reason) = returned_by(&channel, 8);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "GPU worker stopped unexpectedly");
        assert_eq!(
            channel.health().failure(),
            Some("GPU worker stopped unexpectedly")
        );
        let (image, reason) = returned_by(&channel, 12);
        assert_eq!(
            (image.width(), reason.as_str()),
            (12, "GPU worker stopped unexpectedly")
        );
    }

    /// A send refused after the worker's shutdown token was cancelled is a
    /// worker shut down on purpose: the image comes back, the GPU is not
    /// failed.
    #[tokio::test]
    async fn a_send_refused_after_shutdown_hands_the_image_back_only() {
        let (tx, rx) = mpsc::channel::<GpuEncodeRequest>(CHANNEL_CAPACITY);
        let shutdown = CancellationToken::new();
        let channel = Arc::new(GpuEncoderChannel::new(
            tx,
            SharedGpuHealth::new(),
            shutdown.clone(),
        ));
        shutdown.cancel();
        drop(rx);

        let (image, reason) = returned_by(&channel, 8);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "GPU worker is not running");
        assert!(!channel.health().is_failed());
    }

    // =========================================================================
    // The send: a slot is a request's place in its channel
    // =========================================================================

    /// One `width` x 4 tile submitted on `channel`; the future does nothing
    /// until it is polled.
    fn submit(
        channel: &GpuEncoderChannel,
        width: u32,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        submit_with(channel, width, CancellationToken::new())
    }

    fn submit_with(
        channel: &GpuEncoderChannel,
        width: u32,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        submit_chain(
            channel,
            RgbaImage::new(width, 4),
            DdsFormat::BC1,
            1,
            file(width, 4, 1),
            cancel,
        )
    }

    /// One `width` x 4 tile submitted on `channel` with `slot`, level 0
    /// written into it; the future does nothing until it is polled. For a
    /// tile that is not to yield its slot ([`answered`]).
    fn submit_slotted(
        channel: &GpuEncoderChannel,
        width: u32,
        slot: crate::dds::gpu_upload::SlotClaim,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        let tile = submit_lending(channel, width, slot, cancel);
        Box::pin(async move { tile.await.map(answered) })
    }

    /// [`submit_slotted`] for a tile that may yield its slot.
    fn submit_lending(
        channel: &GpuEncoderChannel,
        width: u32,
        slot: crate::dds::gpu_upload::SlotClaim,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileOutcome, DdsError>> {
        let image = RgbaImage::new(width, 4);
        slot.write(&image).expect("the slot is written");
        Box::pin(channel.submit_tile(
            image,
            DdsFormat::BC1,
            1,
            file(width, 4, 1),
            cancel,
            with_slot(slot),
        ))
    }

    /// The outcome of a submission that must be ready on its first poll.
    fn at_once(fut: futures::future::BoxFuture<'_, Result<TileEnd, DdsError>>) -> TileEnd {
        futures::FutureExt::now_or_never(fut)
            .expect("answered on the first poll")
            .expect("no error")
    }

    /// The defensive path: a tile that holds an upload slot and finds its
    /// channel full all the same (never, by construction: a unit's channels
    /// hold one request per slot) comes back at once for the CPU, with its
    /// reason, counted as a fallback and logged at WARN; its slot is free
    /// again and the GPU's health is left alone. Catches: such a tile left
    /// waiting on the channel while it holds a slot, or its slot leaked.
    #[tokio::test]
    async fn a_slotted_tile_that_finds_its_channel_full_is_handed_back_and_warned() {
        use crate::dds::gpu_health::tests::{capture, warnings};
        let (slots, _) = slots_and_coming();
        // A channel smaller than the slot count, which no unit builds.
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(1);
        let channel = handle(tx).with_upload_slots(Some(Arc::clone(&slots)));
        let first = slot_now(&slots, GpuLane::Demand);
        let second = slot_now(&slots, GpuLane::Demand);
        let mut queued = submit_slotted(&channel, 4, first, CancellationToken::new());
        assert!(futures::poll!(&mut queued).is_pending());

        let (outcome, events) = capture(|| {
            at_once(submit_slotted(
                &channel,
                8,
                second,
                CancellationToken::new(),
            ))
        });
        match outcome {
            TileEnd::Cpu {
                image,
                why: CpuWhy::HandedBack(reason),
            } => {
                assert_eq!((image.width(), reason.as_str()), (8, CHANNEL_FULL));
            }
            other => panic!("expected the image back, got {other:?}"),
        }
        assert_eq!(warnings(&events).len(), 1, "{events:?}");
        assert_eq!(
            slots.states(),
            vec!["demand sent", "free"],
            "its slot is free"
        );
        assert!(!channel.health().is_failed());
        let sample = channel.stats().take_sample().expect("the tile");
        assert_eq!(
            (sample.fallback, sample.failed, sample.cancelled),
            (1, 0, 0)
        );
        assert_eq!(
            rx.try_recv().unwrap().image.width(),
            4,
            "the first is queued"
        );
        assert!(rx.try_recv().is_err(), "the second was never sent");
    }

    /// A slotted tile with room in its channel is sent on its first poll.
    #[tokio::test]
    async fn a_slotted_tile_is_sent_without_waiting() {
        let (slots, _) = slots_and_coming();
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(2);
        let channel = handle(tx).with_upload_slots(Some(Arc::clone(&slots)));
        let slot = slot_now(&slots, GpuLane::Demand);
        let mut tile = submit_slotted(&channel, 8, slot, CancellationToken::new());
        assert!(futures::poll!(&mut tile).is_pending());
        let request = rx
            .try_recv()
            .expect("the request reached the worker's side");
        assert_eq!(request.image.width(), 8);
        assert!(request.slot.is_some(), "with its slot");
        drop(request);
        // The reply sender was dropped unanswered: the worker's loss.
        let result = futures::FutureExt::now_or_never(tile).expect("answered at once");
        assert!(result.is_err());
        assert!(!channel.health().is_failed());
        assert_eq!(slots.states(), vec!["free", "free"]);
    }

    /// A closed channel is the refused branch, with or without a slot.
    #[tokio::test]
    async fn a_closed_channel_takes_the_refused_branch() {
        let (tx, rx) = mpsc::channel::<GpuEncodeRequest>(1);
        let channel = Arc::new(handle(tx));
        drop(rx);
        let (_, reason) = returned_by(&channel, 8);
        assert_eq!(reason, "GPU worker stopped unexpectedly");
        assert!(channel.health().is_failed());
    }

    /// A job cancelled before the send leaves without sending, a full
    /// channel or not.
    #[tokio::test]
    async fn a_cancel_before_the_send_leaves_and_publishes_nothing() {
        let clock = FakeClock::new();
        for full in [true, false] {
            let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(1);
            let waiting = full.then(|| one(&tx, &clock, 4));
            let channel = handle(tx);
            let cancel = CancellationToken::new();
            cancel.cancel();
            let outcome = at_once(submit_with(&channel, 8, cancel));
            assert!(matches!(outcome, TileEnd::Cancelled), "full: {full}");
            assert!(!channel.health().is_failed());
            let sample = channel.stats().take_sample().expect("the cancel");
            assert_eq!(sample.cancelled, 1, "full: {full}");
            if waiting.is_some() {
                assert_eq!(rx.try_recv().unwrap().image.width(), 4);
            }
            assert!(rx.try_recv().is_err(), "full: {full}: nothing was sent");
        }
    }

    /// A job cancelled while its tile waits for room in the channel leaves
    /// without sending.
    #[tokio::test]
    async fn a_cancel_while_waiting_for_room_leaves_without_sending() {
        let clock = FakeClock::new();
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(1);
        let _waiting = one(&tx, &clock, 4);
        let channel = handle(tx);
        let cancel = CancellationToken::new();
        let mut tile = submit_with(&channel, 8, cancel.clone());
        assert!(futures::poll!(&mut tile).is_pending());
        cancel.cancel();
        let outcome = futures::FutureExt::now_or_never(tile)
            .expect("the cancelled caller leaves at once")
            .unwrap();
        assert!(matches!(outcome, TileEnd::Cancelled), "{outcome:?}");
        assert_eq!(rx.try_recv().unwrap().image.width(), 4);
        assert!(rx.try_recv().is_err(), "tile 8 was never sent");
    }

    /// A cancel after the send: the request sits in the channel, the caller
    /// leaves as `Cancelled` (counted once), and the worker skips the
    /// request when it reads it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_cancel_after_the_send_leaves_and_the_worker_skips_the_request() {
        let clock = FakeClock::new();
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let (channels, queues) = gpu_lanes(2, 2, health.clone(), shutdown.clone());
        let (processor, open, mut starts) = gated_reporting(SoftwareProcessor);
        let worker = spawn_with(processor, queues, shutdown, health.clone(), &clock);
        let demand = channels.demand.with_clock(clock.shared());

        // The worker holds tile 4 at the gate; tile 5 is buffered.
        let mut in_progress = submit(&demand, 4);
        assert!(futures::poll!(&mut in_progress).is_pending());
        assert_eq!(next_start(&mut starts).await, 4);
        let cancel = CancellationToken::new();
        let mut buffered = submit_with(&demand, 5, cancel.clone());
        assert!(futures::poll!(&mut buffered).is_pending());
        assert_eq!(demand.stats().depth(), 2, "tile 4 in work, tile 5 buffered");

        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, buffered)
            .await
            .expect("the cancelled caller leaves within the guard")
            .unwrap();
        assert!(matches!(outcome, TileEnd::Cancelled), "{outcome:?}");

        // Tile 6 is queued behind the skipped tile 5: the next tile the
        // worker starts is 6.
        let mut after = submit(&demand, 6);
        assert!(futures::poll!(&mut after).is_pending());
        drop(open);
        for (name, tile) in [("tile 4", in_progress), ("tile 6", after)] {
            let outcome = tokio::time::timeout(GUARD, tile)
                .await
                .expect("answered within the guard")
                .unwrap();
            assert!(matches!(outcome, TileEnd::Encoded(_)), "{name}");
        }
        assert_eq!(next_start(&mut starts).await, 6, "tile 5 was skipped");

        let sample = demand.stats().take_sample().expect("the tiles");
        assert_eq!(
            (sample.tiles(), sample.cancelled, sample.depth_now),
            (2, 1, 0),
            "tiles 4 and 6 encoded, tile 5 counted once as cancelled"
        );
        drop(demand);
        drop(channels.prefetch);
        loop_ends(worker).await;
    }

    /// A request without a slot waits when its channel is full; once room
    /// is made it goes through, is answered, and the caller gets the tile.
    #[tokio::test]
    async fn a_request_without_a_slot_is_sent_once_there_is_room() {
        let clock = FakeClock::new();
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(1);
        let _waiting = one(&tx, &clock, 4);
        let channel = handle(tx);
        let mut tile = submit(&channel, 8);
        assert!(futures::poll!(&mut tile).is_pending());
        assert!(
            rx.try_recv().is_ok(),
            "the first request leaves the channel"
        );
        assert!(
            rx.try_recv().is_err(),
            "the waiting send has not gone through: it needs another poll"
        );
        // Room now: the next poll sends it and waits for the reply.
        assert!(futures::poll!(&mut tile).is_pending());
        let request = rx.try_recv().expect("the waiting send arrived");
        assert_eq!(request.image.width(), 8);
        request.answer_as_worker(|_, output| GpuEncodeReply::Processed {
            result: Ok(output),
            timing: GpuTileTiming::default(),
        });
        let outcome = futures::FutureExt::now_or_never(tile)
            .expect("answered at once")
            .unwrap();
        assert!(matches!(outcome, TileEnd::Encoded(_)), "{outcome:?}");
        let sample = channel.stats().take_sample().expect("the tile");
        assert_eq!((sample.tiles(), sample.fallback), (1, 0));
    }

    // =========================================================================
    // The channel against the real loop (software kernel, no GPU required)
    // =========================================================================

    /// A channel and the real worker loop around `processor`, sharing one
    /// health and `clock`.
    fn channel_on<P: TileProcessor + 'static>(
        processor: P,
        clock: &FakeClock,
    ) -> (GpuEncoderChannel, GpuWorkerHandle) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let worker = spawn_with(processor, rx, shutdown.clone(), health.clone(), clock);
        let channel = GpuEncoderChannel::new(tx, health, shutdown).with_clock(clock.shared());
        (channel, worker)
    }

    /// [`channel_on`] a clock nobody advances: every tile is in time.
    fn channel_with<P: TileProcessor + 'static>(
        processor: P,
    ) -> (GpuEncoderChannel, GpuWorkerHandle) {
        channel_on(processor, &FakeClock::new())
    }

    fn mock_channel() -> (GpuEncoderChannel, Option<mpsc::Receiver<GpuEncodeRequest>>) {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        (handle(tx), Some(rx))
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_worker_processes_single_request() {
        let (channel, _worker) = channel_with(SoftwareProcessor);

        let result = tokio::task::spawn_blocking(move || {
            let image = RgbaImage::new(4, 4);
            compress_chain(&channel, image, DdsFormat::BC1, 1, file(4, 4, 1))
        })
        .await
        .expect("spawn_blocking should not panic");

        let data = compressed(result).expect("compress should succeed");
        assert_eq!(data.len(), file_len_of(4)); // 1 block × 8 bytes for BC1
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_worker_processes_multiple_sequential_requests() {
        let (channel, _worker) = channel_with(SoftwareProcessor);
        let channel = Arc::new(channel);

        for i in 0..3 {
            let ch = Arc::clone(&channel);
            let result = tokio::task::spawn_blocking(move || {
                let image = RgbaImage::new(4, 4);
                compress_chain(&ch, image, DdsFormat::BC1, 1, file(4, 4, 1))
            })
            .await
            .expect("spawn_blocking should not panic");

            let data =
                compressed(result).unwrap_or_else(|e| panic!("request {i} should succeed: {e}"));
            assert_eq!(data.len(), file_len_of(4));
        }
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_worker_handles_concurrent_submissions() {
        let (channel, _worker) = channel_with(SoftwareProcessor);
        let channel = Arc::new(channel);

        let mut handles = vec![];
        for _ in 0..6 {
            let ch = Arc::clone(&channel);
            handles.push(tokio::task::spawn_blocking(move || {
                let image = RgbaImage::new(4, 4);
                compress_chain(&ch, image, DdsFormat::BC1, 1, file(4, 4, 1))
            }));
        }

        for handle in handles {
            let result = handle.await.unwrap();
            let data = compressed(result).expect("concurrent compress should succeed");
            assert_eq!(data.len(), file_len_of(4)); // 1 BC1 block = 8 bytes
        }
    }

    /// Dropping the channel handle closes the channel and ends the loop.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_worker_stops_when_channel_dropped() {
        let (channel, worker) = channel_with(SoftwareProcessor);
        drop(channel);
        loop_ends(worker).await;
    }

    /// An unsupported format is refused by the caller's side of the channel:
    /// nothing is sent, so the worker never sees it and no GPU is needed.
    #[tokio::test]
    async fn channel_rejects_unsupported_format_without_sending() {
        let (channel, mut rx) = mock_channel();
        let mut rx = rx.take().expect("receiver");

        let result = tokio::task::spawn_blocking(move || {
            compress_chain(
                &channel,
                RgbaImage::new(4, 4),
                DdsFormat::BC3,
                1,
                file(4, 4, 1),
            )
        })
        .await
        .unwrap();

        assert!(matches!(
            result,
            Err(crate::dds::DdsError::UnsupportedFormat(_))
        ));
        assert!(rx.try_recv().is_err(), "no request may reach the worker");
    }

    /// A panic in the worker reaches the caller instead of leaving it
    /// waiting forever: its tile is the CPU's to build again (#531).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_gpu_worker_panic_does_not_hang_caller() {
        let (channel, _worker) = channel_with(FnProcessor(
            |_: RgbaImage, _: &mut GpuTileTiming| -> Result<(), DdsError> {
                panic!("simulated kernel panic")
            },
        ));

        let result = tokio::task::spawn_blocking(move || {
            let image = RgbaImage::new(4, 4);
            compress_chain(&channel, image, DdsFormat::BC1, 1, file(4, 4, 1))
        })
        .await
        .expect("spawn_blocking should not panic");

        // The image went into the processor: the tile is built again from
        // its chunks (#531).
        let why = rebuilt(result);
        assert!(
            why.contains("GPU worker panicked: simulated kernel panic"),
            "the end should carry the panic, got: {why}"
        );
    }

    /// A processor's error (a buffer mapping failure, say) reaches the
    /// caller, whose tile is the CPU's to build again (#531).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn test_gpu_worker_mapping_error_propagates() {
        let (channel, _worker) =
            channel_with(FnProcessor(|_: RgbaImage, _: &mut GpuTileTiming| {
                Err(DdsError::CompressionFailed(
                    "buffer mapping failed: simulated".to_string(),
                ))
            }));

        let result = tokio::task::spawn_blocking(move || {
            let image = RgbaImage::new(4, 4);
            compress_chain(&channel, image, DdsFormat::BC1, 1, file(4, 4, 1))
        })
        .await
        .expect("spawn_blocking should not panic");

        let why = rebuilt(result);
        assert!(
            why.contains("mapping failed"),
            "the end should mention the mapping failure, got: {why}"
        );
    }

    // =========================================================================
    // The fallback end to end (#420): the encoder, the channel, the real loop
    // =========================================================================

    /// One image through `channel` with its full chain, and through ISPC
    /// when the GPU hands it back, as the encoder does with a tile its GPU
    /// did not take: the DDS file. A tile the GPU took and failed is built
    /// again from its chunks by the encode port (#531); this helper holds
    /// none and reports it as an error that names the rebuild.
    fn encode_through(channel: &GpuEncoderChannel, image: RgbaImage) -> Result<Vec<u8>, DdsError> {
        let (width, height) = image.dimensions();
        let levels = layout::full_chain_levels(width, height) as usize;
        let file = file(width, height, levels);
        match compress_chain(channel, image, DdsFormat::BC1, levels, file)? {
            TileEnd::Encoded(file) => Ok(file),
            TileEnd::Cpu { image, .. } => Ok(ispc_encode(image)),
            TileEnd::Cancelled | TileEnd::CancelledAfterStart { .. } => {
                panic!("nothing cancels these tiles")
            }
            TileEnd::Rebuild { why } => Err(DdsError::CompressionFailed(format!(
                "to be built again from its chunks: {why}"
            ))),
        }
    }

    /// What ISPC alone makes of `image`.
    fn ispc_encode(image: RgbaImage) -> Vec<u8> {
        DdsEncoder::new(DdsFormat::BC1)
            .with_compressor(Arc::new(IspcCompressor))
            .encode(image)
            .unwrap()
    }

    /// Waits until `n` requests are buffered in the channel `raw` sends on,
    /// polling. The sleep and the 5 s bound only guard a wait for a state:
    /// no outcome depends on how long it takes.
    fn buffered(raw: &mpsc::Sender<GpuEncodeRequest>, n: usize) {
        let give_up = Instant::now() + GUARD;
        while raw.max_capacity() - raw.capacity() != n {
            assert!(Instant::now() < give_up, "{n} requests were never queued");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A panic loses the tile in progress, which its caller builds again
    /// from its chunks (#531); the queued tiles and every later one are
    /// encoded by the fallback, byte for byte what ISPC makes; the
    /// health is Failed with the panic's message. (Its one WARN is counted
    /// in `tests/gpu_fallback_warning.rs`, a process of its own.)
    #[test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    fn after_a_panic_the_queue_and_every_later_tile_are_the_ispc_encode() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let raw = tx.clone();
        let health = SharedGpuHealth::new();
        let channel = Arc::new(
            GpuEncoderChannel::new(tx, health.clone(), CancellationToken::new())
                .with_clock(clock.shared()),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let processor = FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
            seen.fetch_add(1, Ordering::SeqCst);
            panic!("Device::poll: device lost")
        });
        // Distinct images, so each caller's file can be checked.
        let sizes = [16, 32, 48];

        let results = std::thread::scope(|scope| {
            let callers: Vec<_> = sizes
                .iter()
                .map(|&size| {
                    let channel = Arc::clone(&channel);
                    scope.spawn(move || (size, encode_through(&channel, varied(size, size))))
                })
                .collect();
            // Every request is queued before the worker starts.
            buffered(&raw, sizes.len());
            let worker =
                scope.spawn(|| run_worker_loop_here(processor, rx, health.clone(), &clock));
            let results: Vec<_> = callers.into_iter().map(|c| c.join().unwrap()).collect();
            worker.join().unwrap();
            results
        });

        let mut failed = 0;
        for (size, result) in results {
            match result {
                Err(e) => {
                    let e = e.to_string();
                    assert!(e.contains("to be built again"), "{e}");
                    assert!(e.contains("GPU worker panicked"), "{e}");
                    failed += 1;
                }
                Ok(dds) => assert!(dds == ispc_encode(varied(size, size)), "{size}: bytes"),
            }
        }
        assert_eq!(failed, 1, "only the tile in progress is lost");

        let later = encode_through(&channel, varied(64, 64)).unwrap();
        assert!(later == ispc_encode(varied(64, 64)), "a later tile: bytes");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "nothing more reached the GPU"
        );

        assert_eq!(
            health.failure(),
            Some("GPU worker panicked: Device::poll: device lost")
        );

        let s = channel.stats().take_sample().expect("a busy sample");
        assert_eq!(
            (s.tiles(), s.failed, s.fallback),
            (0, 0, 4),
            "the fallback encodes, the lost tile's among them (#531), are not GPU tiles"
        );
    }

    /// A send on a closed channel is encoded by the fallback, not failed.
    #[test]
    fn a_tile_sent_to_a_closed_channel_is_the_ispc_encode() {
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        drop(rx);
        let channel = Arc::new(handle(tx));
        let dds = encode_through(&channel, varied(64, 64)).unwrap();
        assert!(dds == ispc_encode(varied(64, 64)), "the bytes differ");
        let s = channel.stats().take_sample().expect("a busy sample");
        assert_eq!((s.tiles(), s.failed, s.fallback), (0, 0, 1));
    }

    // =========================================================================
    // Stage timing through the channel (#419 item 2)
    // =========================================================================

    /// Encodes one 4 x 4 image through `channel` from a blocking thread.
    async fn encode_one(channel: &Arc<GpuEncoderChannel>) -> Result<Vec<u8>, DdsError> {
        let ch = Arc::clone(channel);
        let outcome = tokio::task::spawn_blocking(move || {
            compress_chain(&ch, RgbaImage::new(4, 4), DdsFormat::BC1, 1, file(4, 4, 1))
        })
        .await
        .expect("spawn_blocking should not panic");
        compressed(outcome)
    }

    /// Every answered tile lands in the channel's stats: an encoded one with
    /// the processor's stages and the caller's round trip, one the GPU
    /// failed as a fallback only: its caller builds it again (#531).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_channel_records_each_answered_tile_in_its_stats() {
        let clock = FakeClock::new();
        let ticking = clock.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (channel, _worker) = channel_on(
            FnProcessor(move |_: RgbaImage, timing: &mut GpuTileTiming| {
                if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                    return Err(DdsError::CompressionFailed("simulated".into()));
                }
                ticking.advance(Duration::from_millis(5));
                timing.gpu_mips = Some(Duration::from_millis(1));
                timing.upload = Duration::from_millis(2);
                timing.gpu = Duration::from_millis(3);
                timing.readback = Duration::from_millis(4);
                Ok(())
            }),
            &clock,
        );
        let channel = Arc::new(channel);

        encode_one(&channel).await.expect("first tile encodes");
        let ch = Arc::clone(&channel);
        let second = tokio::task::spawn_blocking(move || {
            compress_chain(&ch, RgbaImage::new(4, 4), DdsFormat::BC1, 1, file(4, 4, 1))
        })
        .await
        .unwrap();
        assert!(rebuilt(second).contains("simulated"));

        let s = channel.stats().take_sample().expect("a busy sample");
        assert_eq!((s.tiles(), s.failed, s.fallback), (1, 0, 1));
        let max = |s: Option<crate::metrics::LatencySummary>| s.unwrap().max_us;
        assert_eq!(max(s.gpu_mips), 1_000);
        assert_eq!(max(s.upload), 2_000);
        assert_eq!(max(s.gpu), 3_000);
        assert_eq!(max(s.readback), 4_000);
        // On the fake clock the tile took 5 ms in the processor and none in
        // the queue, and the round trip is exactly the two.
        assert_eq!(max(s.process), 5_000, "process is the call");
        assert_eq!(max(s.queue_wait), 0);
        assert_eq!(max(s.total), 5_000, "the round trip: {s:?}");
    }

    // =========================================================================
    // Queue depth (#419 item 3)
    // =========================================================================

    /// Waits until `stats` shows `depth` requests (a guard on a state).
    async fn depth_reaches(stats: &GpuEncodeStats, depth: usize) {
        waits_for(&format!("depth {depth}"), || stats.depth() == depth).await;
    }

    /// The depth counts every caller from before its send to its reply:
    /// in progress, buffered, and blocked in `blocking_send` on a full
    /// channel, which the channel's own capacity does not see. It returns
    /// to zero after the burst, and the sample keeps the burst's peak.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn queue_depth_rises_under_a_burst_and_returns_to_zero() {
        // A one-slot channel: of five callers, one is in progress, one is
        // buffered and three are blocked in their send.
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let _worker = spawn_with(
            FnProcessor(move |_: RgbaImage, _: &mut GpuTileTiming| {
                release_rx.recv().unwrap();
                Ok(())
            }),
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        let raw = tx.clone();
        let channel = Arc::new(handle(tx).with_clock(clock.shared()));
        let stats = Arc::clone(channel.stats());

        let callers: Vec<_> = (0..5)
            .map(|_| {
                let ch = Arc::clone(&channel);
                tokio::task::spawn_blocking(move || {
                    compressed(compress_chain(
                        &ch,
                        RgbaImage::new(4, 4),
                        DdsFormat::BC1,
                        1,
                        file(4, 4, 1),
                    ))
                })
            })
            .collect();

        depth_reaches(&stats, 5).await;
        // The counter is raised before the send: wait for the buffered
        // request to reach the channel's one slot too.
        waits_for("the slot filled", || raw.capacity() == 0).await;
        assert_eq!(
            raw.max_capacity() - raw.capacity(),
            1,
            "the channel itself sees only the buffered request"
        );

        for _ in 0..5 {
            release_tx.send(()).unwrap();
        }
        for caller in callers {
            caller.await.unwrap().expect("every caller is answered");
        }
        assert_eq!(stats.depth(), 0, "the burst has drained");

        let s = stats.take_sample().expect("a busy sample");
        assert_eq!((s.depth_now, s.depth_max, s.tiles()), (0, 5, 5));
    }

    /// A caller whose send fails is not left counted, and its image is
    /// counted as handed back to the fallback, not as a failure (#420).
    #[tokio::test]
    async fn queue_depth_is_lowered_when_the_worker_is_gone() {
        let (channel, rx) = mock_channel();
        drop(rx);
        let channel = Arc::new(channel);

        returned_by(&channel, 4);

        assert_eq!(channel.stats().depth(), 0);
        let s = channel
            .stats()
            .take_sample()
            .expect("the request was counted");
        assert_eq!((s.depth_now, s.depth_max), (0, 1));
        assert_eq!(
            (s.tiles(), s.failed, s.fallback),
            (0, 0, 1),
            "the refused send is a fallback"
        );
    }

    /// Every request that comes back without a tile or an image is a failure
    /// in the sample: a worker gone before replying.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn dropped_replies_count_as_failures() {
        // A worker that takes one request and drops it unanswered.
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(CHANNEL_CAPACITY);
        let worker = tokio::task::spawn_blocking(move || drop(rx.blocking_recv()));
        let channel = Arc::new(handle(tx));
        let stats = Arc::clone(channel.stats());

        let err = encode_one(&channel).await.expect_err("reply dropped");
        assert!(err.to_string().contains("dropped response channel"));
        worker.await.unwrap();

        let s = stats.take_sample().expect("a failure");
        assert_eq!((s.tiles(), s.failed, s.depth_now), (0, 1, 0));
    }

    // =========================================================================
    // Two tiles in flight (#425)
    // =========================================================================

    /// The overlap rule, given the processor's depth, the lanes of the
    /// tiles begun (oldest first) and each channel's state: the next tile
    /// is begun only from a request already queued, demand first, never
    /// past the depth or with nothing begun, and never a second prefetch
    /// tile, so a demand request waits behind one prefetch tile at most.
    #[test]
    fn the_next_tile_is_begun_by_depth_lane_and_queue() {
        use GpuLane::{Demand as D, Prefetch as P};
        use QueueState::{Closed, Empty, Ready};
        for (depth, begun, demand, prefetch, next) in [
            // Nothing begun: the idle worker takes by `next_take`.
            (2, &[][..], Ready, Ready, None),
            // Depth one never overlaps.
            (1, &[D][..], Ready, Ready, None),
            (1, &[P][..], Ready, Empty, None),
            // At the depth, nothing more.
            (2, &[D, D][..], Ready, Ready, None),
            (2, &[P, D][..], Ready, Empty, None),
            // Demand is begun behind anything, before prefetch.
            (2, &[D][..], Ready, Ready, Some(D)),
            (2, &[P][..], Ready, Ready, Some(D)),
            (2, &[P][..], Ready, Closed, Some(D)),
            // Prefetch only behind demand, and only with no demand queued.
            (2, &[D][..], Empty, Ready, Some(P)),
            (2, &[D][..], Closed, Ready, Some(P)),
            (2, &[P][..], Empty, Ready, None),
            (3, &[D, P][..], Empty, Ready, None),
            (3, &[D, D][..], Empty, Ready, Some(P)),
            // Nothing queued: the begun tile is finished at once.
            (2, &[D][..], Empty, Empty, None),
            (2, &[P][..], Closed, Closed, None),
        ] {
            assert_eq!(
                next_begin(depth, begun, demand, prefetch, false),
                next,
                "depth {depth}, begun {begun:?}, demand {demand:?}, prefetch {prefetch:?}"
            );
        }
    }

    /// While a demand tile is coming no prefetch tile is begun behind the
    /// tiles in flight, and a queued demand request still is. Catches: the
    /// prefetch tile written ahead begun beside a demand tile while another
    /// demand tile waits for that tile's slot.
    #[test]
    fn no_prefetch_tile_is_begun_while_a_demand_tile_is_coming() {
        use GpuLane::{Demand as D, Prefetch as P};
        use QueueState::{Closed, Empty, Ready};
        for (depth, begun, demand, prefetch, next) in [
            (2, &[D][..], Empty, Ready, None),
            (3, &[D, D][..], Empty, Ready, None),
            (2, &[D][..], Ready, Ready, Some(D)),
            (2, &[P][..], Ready, Ready, Some(D)),
            // A closed demand channel lets nothing through: nothing is held.
            (2, &[D][..], Closed, Ready, Some(P)),
        ] {
            assert_eq!(
                next_begin(depth, begun, demand, prefetch, true),
                next,
                "depth {depth}, begun {begun:?}, demand {demand:?}, prefetch {prefetch:?}"
            );
        }
    }

    /// A tile begins on the first resource set no begun tile holds: a
    /// serial run uses the first set only.
    #[test]
    fn a_tile_begins_on_the_first_free_resource_set() {
        for (busy, set) in [
            ([false, false], Some(0)),
            ([true, false], Some(1)),
            ([false, true], Some(0)),
            ([true, true], None),
        ] {
            assert_eq!(free_set(busy), set, "{busy:?}");
        }
    }

    /// A tile is judged from when it became the oldest tile in flight
    /// (#425): its taking, or the finish of the tile ahead of it, whichever
    /// is later.
    #[test]
    fn a_tile_is_judged_from_its_taking_or_the_finish_of_the_tile_ahead() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        for (case, taken, ahead_finished, from) in [
            ("the worker's first tile", at(0), None, at(0)),
            (
                "taken idle, after the last finish",
                at(5),
                Some(at(3)),
                at(5),
            ),
            ("taken as the last tile finished", at(5), Some(at(5)), at(5)),
            (
                "begun behind a tile that finished later",
                at(5),
                Some(at(9)),
                at(9),
            ),
        ] {
            assert_eq!(judged_from(taken, ahead_finished), from, "{case}");
        }
    }

    /// What the GPU processor refuses before any GPU work, and what it
    /// plans otherwise: the chain's levels and the payload they fill.
    #[test]
    fn a_tile_is_planned_or_refused_before_any_gpu_work() {
        let bc1 = DdsFormat::BC1;
        let full = crate::dds::layout::chain_len(4096, 4096, 13, bc1);
        let plan = plan_tile((4096, 4096), bc1, 13, full).expect("a 4096 tile");
        assert_eq!(plan.levels.len(), 13);
        assert_eq!(plan.bytes, full);
        assert_eq!(plan.bytes + crate::dds::layout::HEADER_LEN, 11_184_952);
        let none = plan_tile((64, 64), bc1, 0, 0).expect("no level, no payload");
        assert!(none.levels.is_empty());

        for (case, (dims, format, levels, payload), error) in [
            (
                "a format the GPU does not encode",
                ((64, 64), DdsFormat::BC3, 7, 0),
                DdsFormat::BC3.ensure_supported().unwrap_err(),
            ),
            (
                "an empty image",
                ((0, 64), bc1, 7, 0),
                DdsError::InvalidDimensions(0, 64),
            ),
            (
                "a file one block longer than its chain",
                ((4096, 4096), bc1, 13, full + 8),
                DdsError::CompressionFailed(format!(
                    "the mipmap chain filled {full} of the {}-byte payload",
                    full + 8
                )),
            ),
        ] {
            let refused = plan_tile(dims, format, levels, payload).expect_err(case);
            assert_eq!(refused.to_string(), error.to_string(), "{case}");
        }
    }

    /// What [`TwoPhase`] saw, by the tile's width.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Begin(u32),
        Finish(u32),
        Abandon(u32),
    }

    type Phases = Arc<std::sync::Mutex<Vec<Phase>>>;

    /// The deadline each finish was given, by the tile's width.
    type Deadlines = Arc<std::sync::Mutex<Vec<(u32, Instant)>>>;

    /// A processor of depth two for the loop's tests: records each begin,
    /// finish and abandon by the tile's width, and each finish's deadline.
    /// Before each finish it reports the width (`finishing`), waits for the
    /// test's word when gated (a dropped sender lets every finish through),
    /// then runs `on_finish`, which may advance the clock, fail or panic.
    /// `on_begin` may fail a begin.
    struct TwoPhase {
        phases: Phases,
        deadlines: Deadlines,
        gate: Option<std::sync::mpsc::Receiver<()>>,
        finishing: Option<mpsc::UnboundedSender<u32>>,
        on_begin: Box<dyn FnMut(u32) -> Result<(), DdsError> + Send>,
        on_finish: Box<dyn FnMut(u32) -> Result<(), DdsError> + Send>,
        /// Set when the processor is dropped, not leaked.
        dropped: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for TwoPhase {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl TwoPhase {
        fn new() -> (Self, Phases) {
            let phases = Phases::default();
            let processor = Self {
                phases: Arc::clone(&phases),
                deadlines: Deadlines::default(),
                gate: None,
                finishing: None,
                on_begin: Box::new(|_| Ok(())),
                on_finish: Box::new(|_| Ok(())),
                dropped: Arc::default(),
            };
            (processor, phases)
        }

        /// Whether the processor has been dropped (not leaked).
        fn dropped(&self) -> Arc<std::sync::atomic::AtomicBool> {
            Arc::clone(&self.dropped)
        }

        /// Gated: each finish waits for one message on the sender, and is
        /// reported as it reaches the gate.
        fn gated(
            mut self,
        ) -> (
            Self,
            std::sync::mpsc::Sender<()>,
            mpsc::UnboundedReceiver<u32>,
        ) {
            let (open, gate) = std::sync::mpsc::channel();
            let (finishing, reached) = mpsc::unbounded_channel();
            self.gate = Some(gate);
            self.finishing = Some(finishing);
            (self, open, reached)
        }

        fn on_finish(
            mut self,
            f: impl FnMut(u32) -> Result<(), DdsError> + Send + 'static,
        ) -> Self {
            self.on_finish = Box::new(f);
            self
        }

        fn on_begin(mut self, f: impl FnMut(u32) -> Result<(), DdsError> + Send + 'static) -> Self {
            self.on_begin = Box::new(f);
            self
        }
    }

    impl PipelinedProcessor for TwoPhase {
        type InFlight = u32;
        const DEPTH: usize = 2;

        fn begin(
            &mut self,
            image: &RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _payload_len: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
        ) -> Result<u32, DdsError> {
            let width = image.width();
            self.phases.lock().unwrap().push(Phase::Begin(width));
            (self.on_begin)(width).map(|()| width)
        }

        fn finish(
            &mut self,
            width: u32,
            image: RgbaImage,
            deadline: Instant,
            _timing: &mut GpuTileTiming,
            _payload: &mut [u8],
        ) -> Result<(), DdsError> {
            assert_eq!(
                image.width(),
                width,
                "each tile finishes with its own image"
            );
            self.deadlines.lock().unwrap().push((width, deadline));
            if let Some(finishing) = &self.finishing {
                let _ = finishing.send(width);
            }
            if let Some(gate) = &self.gate {
                let _ = gate.recv();
            }
            self.phases.lock().unwrap().push(Phase::Finish(width));
            (self.on_finish)(width)
        }

        fn abandon(&mut self, width: u32) {
            self.phases.lock().unwrap().push(Phase::Abandon(width));
        }
    }

    fn phases(phases: &Phases) -> Vec<Phase> {
        phases.lock().unwrap().clone()
    }

    fn encoded(reply: GpuEncodeReply) {
        let (result, _) = processed(reply);
        result.expect("the tile encoded");
    }

    /// With two requests queued, the worker begins the second before it
    /// finishes the first (#425), and finishes them in order.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn with_two_requests_queued_the_second_is_begun_before_the_first_is_finished() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let (processor, seen) = TwoPhase::new();
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        for reply in replies {
            encoded(reply_of(reply).await);
        }
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Finish(8)]);
    }

    /// With one request, the tile is finished at once: the worker does not
    /// wait for a second request that may never come (the channel stays
    /// open, so a wait would never end).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_lone_tile_is_finished_without_waiting_for_another() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let reply = one(&tx, &clock, 4);
        let (processor, seen) = TwoPhase::new();
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        encoded(reply_of(reply).await);
        assert_eq!(phases(&seen), [Begin(4), Finish(4)]);
        assert!(!tx.is_closed(), "the channel was open throughout");
    }

    /// Prefetch tiles alone never overlap: at most one prefetch tile is in
    /// the processor.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn two_prefetch_tiles_are_never_in_the_processor_at_once() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (_demand_tx, prefetch_tx, queues) = lanes();
        let replies = queue(&prefetch_tx, &clock, &[4, 8, 12]);
        let (processor, seen) = TwoPhase::new();
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        for reply in replies {
            encoded(reply_of(reply).await);
        }
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Finish(4),
                Begin(8),
                Finish(8),
                Begin(12),
                Finish(12)
            ]
        );
    }

    /// Demand over prefetch still holds with overlap: with both queued the
    /// demand tile is begun first, and the prefetch tile behind it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn demand_is_begun_first_and_prefetch_behind_it() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let prefetch = one(&prefetch_tx, &clock, 4);
        let demand = one(&demand_tx, &clock, 8);
        let (processor, seen) = TwoPhase::new();
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        encoded(reply_of(demand).await);
        encoded(reply_of(prefetch).await);
        assert_eq!(phases(&seen), [Begin(8), Begin(4), Finish(8), Finish(4)]);
    }

    /// The demand bound stays at one tile (#421, #425): a demand request
    /// that arrives while a prefetch tile is being finished, with more
    /// prefetch queued, waits for that one prefetch tile only. The second
    /// prefetch tile was not begun behind the first, and the demand tile
    /// is begun before it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_request_behind_prefetch_waits_for_one_prefetch_tile() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let prefetch = queue(&prefetch_tx, &clock, &[4, 8]);
        let (processor, open, mut reached) = TwoPhase::new().0.gated();
        let seen = Arc::clone(&processor.phases);
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        // The worker is finishing prefetch 4: it decided what to begin
        // before that.
        assert_eq!(next_start(&mut reached).await, 4);
        assert_eq!(phases(&seen), [Begin(4)], "prefetch 8 is not begun");
        let demand = one(&demand_tx, &clock, 12);
        drop(open);

        encoded(reply_of(demand).await);
        for reply in prefetch {
            encoded(reply_of(reply).await);
        }
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Finish(4),
                Begin(12),
                Begin(8),
                Finish(12),
                Finish(8)
            ]
        );
    }

    /// A late tile hands back the demand tile begun behind it, as it hands
    /// back the demand queue (#420): abandoned, its image back to its
    /// caller, never finished. Not a miss of its own.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_late_tile_hands_back_the_demand_tile_begun_behind_it() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let ticking = clock.clone();
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_finish(move |width| {
            if width == 4 {
                ticking.advance(LATE);
            }
            Ok(())
        });
        let health = SharedGpuHealth::new();
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        let mut replies = replies.into_iter();
        let (result, timing) = processed(reply_of(replies.next().unwrap()).await);
        assert!(
            result.is_ok() && timing.process >= TILE_DEADLINE,
            "4 was late"
        );
        let (image, reason) = returned(reply_of(replies.next().unwrap()).await);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "a GPU tile ahead of it missed its deadline");
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Abandon(8)]);
        assert!(!health.is_failed(), "one late tile does not fail the GPU");
    }

    /// Prefetch has no deadline (#421): a prefetch tile begun behind a late
    /// demand tile is finished, not handed back. It is not a second miss
    /// (#425): with two misses failing the GPU, the GPU stays healthy, and
    /// the prefetch tile's finish has the whole deadline from the late
    /// tile's finish.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_late_tile_leaves_the_prefetch_tile_begun_behind_it() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let demand = one(&demand_tx, &clock, 4);
        let prefetch = one(&prefetch_tx, &clock, 8);
        let ticking = clock.clone();
        let (processor, seen) = TwoPhase::new();
        let deadlines = Arc::clone(&processor.deadlines);
        let processor = processor.on_finish(move |width| {
            if width == 4 {
                ticking.advance(LATE);
            }
            Ok(())
        });
        let health = SharedGpuHealth::new();
        let rule = HangRule {
            deadline: TILE_DEADLINE,
            misses: 2,
        };
        let _worker = spawn_tile_worker_with_clock(
            processor,
            queues,
            CancellationToken::new(),
            health.clone(),
            rule,
            clock.shared(),
        );
        encoded(reply_of(demand).await);
        encoded(reply_of(prefetch).await);
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Finish(8)]);
        assert!(!health.is_failed(), "one late tile is one miss of two");
        let start = clock.base;
        assert_eq!(
            *deadlines.lock().unwrap(),
            [
                (4, start + TILE_DEADLINE),
                (8, start + LATE + TILE_DEADLINE)
            ]
        );
    }

    /// A panic in one tile fails that tile and hands back the one begun
    /// behind it, with its image (#420): nothing more is asked of the
    /// processor, not even an abandon.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_hands_back_the_tile_begun_behind_it() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_finish(|width| panic!("kernel asserted on width {width}"));
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        loop_ends(handle).await;
        let mut replies = replies.into_iter();
        let (first, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            error_text(&first),
            "Compression failed: GPU worker panicked: kernel asserted on width 4"
        );
        let (image, reason) = returned(reply_of(replies.next().unwrap()).await);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "GPU worker panicked: kernel asserted on width 4");
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4)]);
        assert!(health.is_failed());
    }

    /// The miss that fails the GPU abandons the tile begun behind it and
    /// hands its image back, with the rest of the queue (#420).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn failing_the_gpu_hands_back_the_tile_begun_behind_it() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let (processor, seen) = TwoPhase::new();
        let processor =
            processor.on_finish(|_| Err(DdsError::CompressionFailed("device destroyed".into())));
        let health = SharedGpuHealth::new();
        let rule = HangRule {
            deadline: TILE_DEADLINE,
            misses: 1,
        };
        let handle = spawn_tile_worker_with_clock(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            rule,
            clock.shared(),
        );
        loop_ends(handle).await;
        let mut replies = replies.into_iter();
        let (first, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(error_text(&first), "Compression failed: device destroyed");
        for width in [8, 12] {
            let (image, reason) = returned(reply_of(replies.next().unwrap()).await);
            assert_eq!(image.width(), width);
            assert_eq!(
                reason,
                "1 tiles in a row failed on the GPU, the last with: \
                 Compression failed: device destroyed"
            );
        }
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Abandon(8)]);
        assert!(health.is_failed());
    }

    /// A shutdown finishes both tiles begun and answers them, then fails
    /// the queue (#464).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_finishes_the_tiles_begun_then_fails_the_queue() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let (processor, open, mut reached) = TwoPhase::new().0.gated();
        let seen = Arc::clone(&processor.phases);
        let shutdown = CancellationToken::new();
        let handle = spawn_with(
            processor,
            rx,
            shutdown.clone(),
            SharedGpuHealth::new(),
            &clock,
        );
        assert_eq!(next_start(&mut reached).await, 4);
        shutdown.cancel();
        drop(open);
        loop_ends(handle).await;
        let mut replies = replies.into_iter();
        for _ in [4, 8] {
            encoded(reply_of(replies.next().unwrap()).await);
        }
        let (last, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            error_text(&last),
            "Compression failed: GPU worker shut down"
        );
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Finish(8)]);
    }

    /// A tile whose begin failed is answered with its error in its turn,
    /// after the tile begun before it, and judged in that order.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_whose_begin_failed_is_answered_in_its_turn() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_begin(|width| match width {
            8 => Err(DdsError::CompressionFailed("no upload buffer".into())),
            _ => Ok(()),
        });
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
        );
        let mut replies = replies.into_iter();
        encoded(reply_of(replies.next().unwrap()).await);
        let (second, _) = processed(reply_of(replies.next().unwrap()).await);
        assert_eq!(error_text(&second), "Compression failed: no upload buffer");
        encoded(reply_of(replies.next().unwrap()).await);
        assert_eq!(
            phases(&seen),
            [Begin(4), Begin(8), Finish(4), Begin(12), Finish(12)]
        );
    }

    /// One late demand tile with a prefetch tile begun behind it is one
    /// miss (#425): the prefetch tile is judged from the late tile's
    /// finish, so it is in time and clears the misses. One more late tile
    /// then does not fail the GPU, where the prefetch tile counted late
    /// would have made it the third miss in a row of the production rule.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn one_late_tile_with_a_prefetch_tile_begun_behind_it_is_one_miss() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let demand = one(&demand_tx, &clock, 4);
        let prefetch = one(&prefetch_tx, &clock, 8);
        let ticking = clock.clone();
        let (processor, seen) = TwoPhase::new();
        // Every demand tile runs late; the prefetch tile takes no time of
        // its own.
        let processor = processor.on_finish(move |width| {
            if width != 8 {
                ticking.advance(LATE);
            }
            Ok(())
        });
        let health = SharedGpuHealth::new();
        let _worker = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        let (_, late) = processed(reply_of(demand).await);
        assert!(late.process >= TILE_DEADLINE, "4 was late");
        let (result, behind) = processed(reply_of(prefetch).await);
        result.expect("the prefetch tile encoded");
        assert!(
            behind.process >= TILE_DEADLINE,
            "its time in the worker includes the late tile's"
        );
        let (result, _) = processed(reply_of(one(&demand_tx, &clock, 12)).await);
        result.expect("the next late tile encoded");
        assert!(!health.is_failed(), "two misses, not three in a row");
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(8),
                Finish(4),
                Finish(8),
                Begin(12),
                Finish(12)
            ]
        );
    }

    /// A tile begun behind an in-time tile is judged from that tile's
    /// finish (#425): its finish gets the whole deadline from there, and
    /// two tiles each just inside it are both in time, though the second's
    /// time from its taking is past it. One miss would fail the GPU here.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_behind_an_in_time_tile_is_judged_from_that_tiles_finish() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let ticking = clock.clone();
        let (processor, seen) = TwoPhase::new();
        let deadlines = Arc::clone(&processor.deadlines);
        let processor = processor.on_finish(move |_| {
            ticking.advance(IN_TIME);
            Ok(())
        });
        let health = SharedGpuHealth::new();
        let rule = HangRule {
            deadline: TILE_DEADLINE,
            misses: 1,
        };
        let _worker = spawn_tile_worker_with_clock(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            rule,
            clock.shared(),
        );
        let mut times = Vec::new();
        for reply in replies {
            let (result, timing) = processed(reply_of(reply).await);
            result.expect("the tile encoded");
            times.push(timing.process);
        }
        assert_eq!(times, [IN_TIME, IN_TIME + IN_TIME], "from each taking");
        assert!(!health.is_failed(), "neither tile missed");
        let start = clock.base;
        assert_eq!(
            *deadlines.lock().unwrap(),
            [
                (4, start + TILE_DEADLINE),
                (8, start + IN_TIME + TILE_DEADLINE)
            ]
        );
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Finish(8)]);
    }

    /// Three demand tiles, each just inside the deadline and each begun
    /// behind the one before (#425), are all in time: none is handed back
    /// for the others' time, as none was when the worker ran them one at a
    /// time. The first is begun alone, the others behind another.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn three_tiles_each_under_the_deadline_overlapped_are_all_in_time() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        let ticking = clock.clone();
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_finish(move |_| {
            ticking.advance(IN_TIME);
            Ok(())
        });
        let health = SharedGpuHealth::new();
        let _worker = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        let mut overlapped = Vec::new();
        for reply in replies {
            let (result, timing) = processed(reply_of(reply).await);
            result.expect("the tile encoded");
            overlapped.push(timing.overlapped);
        }
        assert_eq!(overlapped, [false, true, true]);
        assert!(!health.is_failed());
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(8),
                Finish(4),
                Begin(12),
                Finish(8),
                Finish(12)
            ]
        );
    }

    /// A device lost from outside while a tile is being finished and
    /// another is begun behind it: the one finishing is answered with its
    /// result, the one begun is handed back with its image, not finished on
    /// the dead device, and the loop ends as for a lost device.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_device_lost_from_outside_hands_back_the_tile_begun_behind() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8]);
        let (processor, open, mut reached) = TwoPhase::new().0.gated();
        let seen = Arc::clone(&processor.phases);
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        assert_eq!(next_start(&mut reached).await, 4);
        health.fail("device lost");
        drop(open);
        loop_ends(handle).await;
        let mut replies = replies.into_iter();
        encoded(reply_of(replies.next().unwrap()).await);
        let (image, reason) = returned(reply_of(replies.next().unwrap()).await);
        assert_eq!((image.width(), reason.as_str()), (8, "device lost"));
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Abandon(8)]);
    }

    /// The miss that fails the GPU hands back a prefetch tile begun behind
    /// it too, with its image (#420): a failed GPU takes nothing more, and
    /// the prefetch lane's having no deadline does not keep it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn failing_the_gpu_hands_back_the_prefetch_tile_begun_behind_it() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let demand = one(&demand_tx, &clock, 4);
        let prefetch = one(&prefetch_tx, &clock, 8);
        let (processor, seen) = TwoPhase::new();
        let processor =
            processor.on_finish(|_| Err(DdsError::CompressionFailed("device destroyed".into())));
        let health = SharedGpuHealth::new();
        let rule = HangRule {
            deadline: TILE_DEADLINE,
            misses: 1,
        };
        let handle = spawn_tile_worker_with_clock(
            processor,
            queues,
            CancellationToken::new(),
            health.clone(),
            rule,
            clock.shared(),
        );
        loop_ends(handle).await;
        let (first, _) = processed(reply_of(demand).await);
        assert_eq!(error_text(&first), "Compression failed: device destroyed");
        let (image, reason) = returned(reply_of(prefetch).await);
        assert_eq!(image.width(), 8);
        assert_eq!(
            reason,
            "1 tiles in a row failed on the GPU, the last with: \
             Compression failed: device destroyed"
        );
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Abandon(8)]);
        assert!(health.is_failed());
    }

    /// A panic hands back a prefetch tile begun behind the tile whose call
    /// panicked, with its image (#420).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_hands_back_the_prefetch_tile_begun_behind_it() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let demand = one(&demand_tx, &clock, 4);
        let prefetch = one(&prefetch_tx, &clock, 8);
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_finish(|width| panic!("kernel asserted on width {width}"));
        let health = SharedGpuHealth::new();
        let handle = spawn_with(
            processor,
            queues,
            CancellationToken::new(),
            health.clone(),
            &clock,
        );
        loop_ends(handle).await;
        let (first, _) = processed(reply_of(demand).await);
        assert_eq!(
            error_text(&first),
            "Compression failed: GPU worker panicked: kernel asserted on width 4"
        );
        let (image, reason) = returned(reply_of(prefetch).await);
        assert_eq!(image.width(), 8);
        assert_eq!(reason, "GPU worker panicked: kernel asserted on width 4");
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4)]);
        assert!(health.is_failed());
    }

    // =========================================================================
    // Full-tile GPU pipeline tests (require GPU hardware)
    // =========================================================================

    /// The adapter the hardware tests use, as an entry of `gpu.devices`:
    /// `XEL_TEST_GPU_DEVICE`, `integrated` by default.
    fn test_gpu_device() -> String {
        std::env::var("XEL_TEST_GPU_DEVICE").unwrap_or_else(|_| "integrated".to_string())
    }

    /// The hardware tests' adapter, selected by a session's rules
    /// (`tests/support/gpu_adapter.rs`); `None`, with the reason on stderr,
    /// when the host has none: the test skips.
    fn test_gpu() -> Option<SuiteGpu> {
        SuiteGpu::select(&test_gpu_device())
            .map_err(|e| eprintln!("Skipping: no usable GPU ({e})"))
            .ok()
    }

    /// A device and queue on the hardware tests' adapter, opened as the
    /// service opens a GPU, for the tests of the processor itself.
    ///
    /// `None` only when the host has no adapter for the tests
    /// ([`test_gpu`]): the test skips. An adapter that cannot be opened
    /// panics: a test of the GPU must not pass without it.
    fn gpu_resources_or_skip() -> Option<(wgpu::Device, wgpu::Queue)> {
        Some(
            test_gpu()?
                .open(&SharedGpuHealth::new())
                .expect("the GPU opens"),
        )
    }

    /// A slotted processor and the tile the worker writes itself, for a
    /// `size` x `size` tile (#486).
    struct SlotRig {
        slotted: WgpuTileProcessor,
        slots: Arc<crate::dds::gpu_upload::UploadSlots>,
        health: SharedGpuHealth,
        image: RgbaImage,
        want: Vec<u8>,
        levels: usize,
        payload_len: usize,
    }

    impl SlotRig {
        fn new(size: u32) -> Option<Self> {
            let (device, queue) = gpu_resources_or_skip()?;
            let image = varied(size, size);
            let levels = layout::full_chain_levels(size, size);
            let payload_len = layout::chain_len(size, size, levels, DdsFormat::BC1);
            let levels = levels as usize;
            let mut plain =
                WgpuTileProcessor::new(device.clone(), queue.clone(), Bc1Kernel::default());
            let mut want = vec![0; payload_len];
            plain
                .process(
                    image.clone(),
                    DdsFormat::BC1,
                    levels,
                    Instant::now() + TILE_DEADLINE,
                    &mut GpuTileTiming::default(),
                    &mut want,
                )
                .unwrap();
            let health = SharedGpuHealth::new();
            let mut slotted = WgpuTileProcessor::new(device, queue, Bc1Kernel::default())
                .with_upload_slots(size, health.clone());
            slotted.publish_slots().unwrap();
            let slots = slotted.upload_slots().expect("slotted");
            assert_eq!(slots.states(), vec!["free", "free"]);
            Some(Self {
                slotted,
                slots,
                health,
                image,
                want,
                levels,
                payload_len,
            })
        }

        fn claim(&self) -> crate::dds::gpu_upload::SlotClaim {
            let claim =
                pollster::block_on(self.slots.claim(GpuLane::Demand, Instant::now())).unwrap();
            claim.write(&self.image).unwrap();
            claim
        }

        fn begin(
            &mut self,
            claim: crate::dds::gpu_upload::SlotClaim,
            payload_len: usize,
        ) -> Result<WgpuTile, DdsError> {
            self.slotted.begin_written(
                claim,
                &self.image,
                DdsFormat::BC1,
                self.levels,
                payload_len,
                Instant::now() + TILE_DEADLINE,
                &mut GpuTileTiming::default(),
            )
        }

        /// A tile through a claimed slot, finished: its bytes.
        fn tile(&mut self) -> Vec<u8> {
            let claim = self.claim();
            let tile = self.begin(claim, self.payload_len).unwrap();
            let mut got = vec![0; self.payload_len];
            self.slotted
                .finish(
                    tile,
                    self.image.clone(),
                    Instant::now() + TILE_DEADLINE,
                    &mut GpuTileTiming::default(),
                    &mut got,
                )
                .unwrap();
            got
        }
    }

    /// A tile whose caller writes level 0 into an upload slot is the tile
    /// the worker makes writing it itself, byte for byte, the first time
    /// and again through the republished slot, with rows 256-byte aligned
    /// (256) and not (260) (#486). Run with
    /// `cargo test -p xearthlayer --features external-tests --lib a_tile_through_an_upload_slot -- --test-threads=4`.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn a_tile_through_an_upload_slot_is_the_tile_the_worker_writes() {
        for size in [256, 260] {
            let Some(mut rig) = SlotRig::new(size) else {
                return;
            };
            assert!(rig.tile() == rig.want, "{size}: the bytes differ");
            assert_eq!(rig.slots.states(), vec!["free", "free"], "published again");
            assert!(rig.tile() == rig.want, "{size}: the second tile differs");
            assert!(rig.tile() == rig.want, "{size}: the third tile differs");
            let mut timing = GpuTileTiming::default();
            assert!(
                rig.slotted
                    .begin(
                        &rig.image,
                        DdsFormat::BC1,
                        rig.levels,
                        rig.payload_len,
                        Instant::now() + TILE_DEADLINE,
                        &mut timing
                    )
                    .is_err(),
                "with its slots out, the worker does not write level 0"
            );
        }
    }

    /// An abandoned tile's slot is published again, made again, and a tile
    /// through it is the tile the worker writes (#486).
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn an_abandoned_tile_publishes_its_slot_again() {
        let Some(mut rig) = SlotRig::new(256) else {
            return;
        };
        let claim = rig.claim();
        let tile = rig.begin(claim, rig.payload_len).unwrap();
        assert_eq!(
            rig.slots.states().iter().filter(|s| **s == "free").count(),
            1
        );
        rig.slotted.abandon(tile);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        assert!(rig.tile() == rig.want, "the re-made slot's tile differs");
    }

    /// On a failed GPU an abandoned tile's slot is not made again: it stays
    /// taken over for the worker's guard to close (#486).
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn a_failed_gpu_keeps_an_abandoned_slot_taken_over() {
        let Some(mut rig) = SlotRig::new(256) else {
            return;
        };
        let claim = rig.claim();
        let tile = rig.begin(claim, rig.payload_len).unwrap();
        rig.health.fail("test");
        rig.slotted.abandon(tile);
        let states = rig.slots.states();
        assert_eq!(states.len(), 2);
        assert_eq!(states.iter().filter(|s| **s == "free").count(), 1);
    }

    /// A tile that fails to begin publishes its slot again too (#486).
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn a_tile_that_fails_to_begin_publishes_its_slot_again() {
        let Some(mut rig) = SlotRig::new(256) else {
            return;
        };
        let claim = rig.claim();
        assert!(rig.begin(claim, rig.payload_len - 1).is_err());
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        assert!(rig.tile() == rig.want, "the re-made slot's tile differs");
    }

    /// A real GPU unit for `tile` x `tile` tiles on the hardware tests'
    /// adapter, started as the service starts one
    /// (`tests/support/gpu_unit.rs`): the production processor with its
    /// upload slots, the worker, a channel per lane, the start trial.
    ///
    /// `None` only when the host has no adapter for the tests
    /// ([`test_gpu`]): the test skips. An adapter that cannot be opened, a
    /// start trial that fails and a unit not ready in time panic: a test
    /// built on the unit must not pass without it.
    fn gpu_unit(tile: u32) -> Option<(Arc<crate::dds::units::ComputeUnits>, GpuWorkerHandle)> {
        let gpu = test_gpu()?;
        let health = SharedGpuHealth::new();
        let (device, queue) = gpu.open(&health).expect("the GPU opens");
        Some(start_unit(&gpu, device, queue, health, tile, None).expect("the GPU unit starts"))
    }

    /// One empty `size` x `size` tile of one level through the demand
    /// channel of the one unit of `units`, as a session sends it: a slot
    /// claimed, level 0 written into it on the calling thread, sent. The
    /// DDS file; a tile the GPU does not encode fails the test.
    async fn through_a_slot(
        units: &crate::dds::units::ComputeUnits,
        size: u32,
    ) -> Result<Vec<u8>, DdsError> {
        let tile = TileForGpu {
            image: RgbaImage::new(size, size),
            format: DdsFormat::BC1,
            mipmap_count: 1,
            output: file(size, size, 1),
            reservation: None,
            in_depth: None,
        };
        let channel = units.gpus()[0].channel(GpuLane::Demand);
        let sent = channel
            .send_tile(tile, &CancellationToken::new(), &Inline)
            .await;
        let end = match sent {
            Ok(end) => end?,
            Err(never) => match never {},
        };
        match end {
            TileEnd::Encoded(file) => Ok(file),
            other => panic!("the GPU did not encode the tile: {other:?}"),
        }
    }

    /// Single request through a unit's upload slot and its worker.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_pipeline_single_request() {
        let Some((units, mut worker)) = gpu_unit(4) else {
            return;
        };
        let data = through_a_slot(&units, 4)
            .await
            .expect("pipeline compress should succeed");
        // 1 block × 8 bytes for BC1
        assert_eq!(data.len(), file_len_of(4));
        worker.stop(Duration::from_secs(10)).await;
    }

    /// Multiple sequential requests reuse the slots the first ones used.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_pipeline_sequential_requests() {
        let Some((units, mut worker)) = gpu_unit(4) else {
            return;
        };
        for i in 0..3 {
            let data = through_a_slot(&units, 4)
                .await
                .unwrap_or_else(|e| panic!("request {i} should succeed: {e}"));
            assert_eq!(data.len(), file_len_of(4));
        }
        worker.stop(Duration::from_secs(10)).await;
    }

    /// Concurrent submissions wait their turn for the unit's two slots.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_pipeline_concurrent_submissions() {
        let Some((units, mut worker)) = gpu_unit(4) else {
            return;
        };
        let sent = futures::future::join_all((0..6).map(|_| through_a_slot(&units, 4))).await;
        for result in sent {
            let data = result.expect("concurrent pipeline compress should succeed");
            assert_eq!(data.len(), file_len_of(4));
        }
        worker.stop(Duration::from_secs(10)).await;
    }

    /// Worker shuts down cleanly when its channels are closed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_pipeline_worker_shutdown() {
        let Some((units, mut worker)) = gpu_unit(4) else {
            return;
        };

        // The registry holds the unit and its channels: dropped, both
        // channels close. 10 s only guards a hang, a real device's release
        // may be slow.
        drop(units);

        worker
            .wait(std::time::Duration::from_secs(10))
            .await
            .expect("worker should stop within timeout")
            .expect("worker should not panic");
    }

    /// Full pipeline with 4096×4096 tile (realistic workload).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    async fn test_pipeline_full_tile_4096x4096() {
        let Some((units, mut worker)) = gpu_unit(4096) else {
            return;
        };
        let data = through_a_slot(&units, 4096)
            .await
            .expect("GPU compression should succeed");
        // BC1: 1024×1024 blocks × 8 bytes = 8388608 bytes
        assert_eq!(data.len(), crate::dds::layout::HEADER_LEN + 8_388_608);
        worker.stop(Duration::from_secs(10)).await;
    }

    /// A tile that fails on the GPU leaves nothing behind for the next
    /// (#423 review): one good tile, one whose deadline has already passed
    /// (its poll times out with the readback buffer's map still pending),
    /// then five good tiles, every one encoded and byte for byte a fresh
    /// processor's. With the kept resources reused after the failure, each
    /// of the five failed (`BufferStillMapped`, then a submission index
    /// that was never returned), and the GPU was off for the session.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn a_failed_tile_leaves_the_next_tiles_to_fresh_resources() {
        const SIZE: u32 = 4096;
        let levels = crate::dds::layout::full_chain_levels(SIZE, SIZE);
        let Some((device, queue)) = gpu_resources_or_skip() else {
            return;
        };
        let Some((fresh_device, fresh_queue)) = gpu_resources_or_skip() else {
            return;
        };
        let mut worker = WgpuTileProcessor::new(device, queue, Bc1Kernel::default());
        let mut fresh = WgpuTileProcessor::new(fresh_device, fresh_queue, Bc1Kernel::default());
        let encode = |processor: &mut WgpuTileProcessor, deadline: Instant| {
            let mut payload =
                vec![0; crate::dds::layout::chain_len(SIZE, SIZE, levels, DdsFormat::BC1)];
            processor
                .process(
                    varied(SIZE, SIZE),
                    DdsFormat::BC1,
                    levels as usize,
                    deadline,
                    &mut GpuTileTiming::default(),
                    &mut payload,
                )
                .map(|()| payload)
        };
        // Generous: only a guard against a hung GPU.
        let in_time = || Instant::now() + Duration::from_secs(60);

        let expected = encode(&mut fresh, in_time()).expect("the fresh processor's tile");
        let first = encode(&mut worker, in_time()).expect("the first tile");
        assert!(first == expected, "the first tile is the fresh one's");
        let late = encode(&mut worker, Instant::now());
        assert!(
            late.as_ref()
                .is_err_and(|e| e.to_string().contains("timed out")),
            "the tile past its deadline times out: {:?}",
            late.map(|p| p.len())
        );
        for tile in 1..=5 {
            let payload = encode(&mut worker, in_time())
                .unwrap_or_else(|e| panic!("tile {tile} after the late one: {e}"));
            assert!(payload == expected, "tile {tile} is the fresh one's");
        }
    }

    /// The payload the GPU path wrote before #424, for comparison: the
    /// CPU's chain (`MipmapGenerator`, padded as the CPU pads a level),
    /// each level uploaded as its own texture and compressed by the same
    /// BC1 kernel into its place. `kernel` names which one, so a worker
    /// running a kernel is compared with that kernel's own reference.
    fn cpu_chain_on_the_gpu_kernel(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        kernel: Bc1Kernel,
        image: &RgbaImage,
        levels: usize,
    ) -> Vec<u8> {
        use crate::dds::compressor::pad_to_block_multiple;
        let chain: Vec<RgbaImage> =
            crate::dds::MipmapGenerator::generate_chain_with_count(image, levels)
                .iter()
                .map(|l| pad_to_block_multiple(l).into_owned())
                .collect();
        let bytes: usize = chain
            .iter()
            .map(|l| crate::dds::layout::level_len(l.width(), l.height(), DdsFormat::BC1))
            .sum();
        let output = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: bytes as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let plan =
            crate::dds::gpu_mips::chain_plan(image.width(), image.height(), levels, DdsFormat::BC1);
        let mut encoder_kernel = Bc1Encoder::new(kernel, device, queue);
        let mut views = Vec::new();
        let mut textures = Vec::new();
        for level in &chain {
            let size = wgpu::Extent3d {
                width: level.width(),
                height: level.height(),
                depth_or_array_layers: 1,
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                texture.as_image_copy(),
                level.as_raw(),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(level.width() * 4),
                    rows_per_image: Some(level.height()),
                },
                size,
            );
            views.push(texture.create_view(&Default::default()));
            textures.push(texture);
        }
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            match &mut encoder_kernel {
                Bc1Encoder::FitRefine(pipeline) => {
                    let binds: Vec<_> = views
                        .iter()
                        .zip(&plan)
                        .map(|(view, planned)| {
                            pipeline.bind_level(device, queue, view, &output, planned)
                        })
                        .collect();
                    pipeline.record(&mut pass, &binds, &plan);
                }
                Bc1Encoder::BlockCompression(compressor) => {
                    for (view, planned) in views.iter().zip(&plan) {
                        compressor.add_compression_task(
                            block_compression::CompressionVariant::BC1,
                            view,
                            planned.padded_width,
                            planned.padded_height,
                            &output,
                            None,
                            Some(planned.offset as u32),
                        );
                    }
                    compressor.compress(&mut pass);
                }
            }
        }
        encoder.copy_buffer_to_buffer(&output, 0, &readback, 0, bytes as u64);
        queue.submit(std::iter::once(encoder.finish()));
        readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, |r| r.unwrap());
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .expect("the GPU finishes");
        let data = readback.slice(..).get_mapped_range().unwrap().to_vec();
        data
    }

    /// A block of two colours keeps both when their difference is at right
    /// angles to the bounding box's diagonal (#484 review): the power
    /// iteration seeded with that diagonal came to a zero axis, and the
    /// block was encoded as its mean, one flat colour.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn a_two_colour_block_keeps_both_colours() {
        let Some((device, queue)) = gpu_resources_or_skip() else {
            eprintln!("Skipping: no usable GPU");
            return;
        };
        let mut processor = WgpuTileProcessor::new(device, queue, Bc1Kernel::default());
        let image = RgbaImage::from_fn(4, 4, |x, _| {
            if x < 2 {
                image::Rgba([160, 0, 0, 255])
            } else {
                image::Rgba([0, 96, 128, 255])
            }
        });
        let mut block = vec![0; 8];
        processor
            .process(
                image,
                DdsFormat::BC1,
                1,
                Instant::now() + Duration::from_secs(60),
                &mut GpuTileTiming::default(),
                &mut block,
            )
            .expect("the block");
        let endpoints = [
            u16::from_le_bytes([block[0], block[1]]),
            u16::from_le_bytes([block[2], block[3]]),
        ];
        let indices = u32::from_le_bytes([block[4], block[5], block[6], block[7]]);
        let index = |texel: u32| ((indices >> (2 * texel)) & 3) as usize;
        let (left, right) = (index(0), index(2));
        assert!(left < 2 && right < 2, "each colour is an endpoint");
        assert!(
            (0..16).all(|t| index(t) == if t % 4 < 2 { left } else { right }),
            "every texel has its side's colour: {indices:#034b}"
        );
        // RGB565: red 160 is 19 or 20 of 31, and the other colour has none.
        assert!(endpoints[left] >> 11 >= 19, "the left colour is the red");
        assert_eq!(endpoints[right] >> 11, 0, "the right colour has no red");
    }

    /// The acceptance test of #424's byte identity: the processor's tile
    /// (level 0 uploaded, the chain built by the mip shader, every level in
    /// one submission) is byte for byte the tile the GPU path wrote before
    /// (the CPU's chain, each level uploaded and compressed by the same
    /// kernel), for a full 4096 chain, a truncated one, odd and non-square
    /// sizes and the sub-block tail, on one processor, back to back, so the
    /// kept resources and their re-sizing are covered too.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn the_gpu_chain_encodes_as_the_cpu_chain_did() {
        let Some((device, queue)) = gpu_resources_or_skip() else {
            eprintln!("Skipping: no usable GPU");
            return;
        };
        for kernel in [Bc1Kernel::BlockCompression, Bc1Kernel::FitRefine] {
            let mut processor = WgpuTileProcessor::new(device.clone(), queue.clone(), kernel);
            let full = |w, h| crate::dds::layout::full_chain_levels(w, h) as usize;
            for (w, h, levels) in [
                (4096, 4096, full(4096, 4096)),
                (4096, 4096, 5),
                (4096, 4096, full(4096, 4096)),
                (64, 64, full(64, 64)),
                (1001, 777, full(1001, 777)),
                (37, 23, full(37, 23)),
                (256, 64, full(256, 64)),
                (6, 6, 2),
                // One level: no mip pass, level 0 straight to the kernel.
                (4096, 4096, 1),
                (37, 23, 1),
                (4, 4, 1),
            ] {
                let image = varied(w, h);
                let expected = cpu_chain_on_the_gpu_kernel(&device, &queue, kernel, &image, levels);
                let mut payload = vec![0; expected.len()];
                processor
                    .process(
                        image,
                        DdsFormat::BC1,
                        levels,
                        Instant::now() + Duration::from_secs(60),
                        &mut GpuTileTiming::default(),
                        &mut payload,
                    )
                    .unwrap_or_else(|e| panic!("{kernel:?}, {w}x{h}, {levels} levels: {e}"));
                let differ = payload
                    .iter()
                    .zip(&expected)
                    .filter(|(a, b)| a != b)
                    .count();
                assert_eq!(
                    differ, 0,
                    "{kernel:?}, {w}x{h}, {levels} levels: bytes differ"
                );
            }
        }
    }

    /// The acceptance test of #425's byte identity, on the processor: two
    /// tiles begun at once, each on its own resource set, are each the
    /// tile encoded alone; an abandoned tile leaves its set to fresh
    /// resources and the other set untouched; a tile that runs late with
    /// another begun behind it fails alone, and the other is still right.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn two_tiles_in_flight_encode_as_one_at_a_time() {
        let Some((device, queue)) = gpu_resources_or_skip() else {
            eprintln!("Skipping: no usable GPU");
            return;
        };
        for kernel in [Bc1Kernel::BlockCompression, Bc1Kernel::FitRefine] {
            let mut processor = WgpuTileProcessor::new(device.clone(), queue.clone(), kernel);
            let levels = |w: u32| crate::dds::layout::full_chain_levels(w, w) as usize;
            let tile = |size: u32, seed: u32| {
                RgbaImage::from_fn(size, size, |x, y| {
                    let h = (u64::from(y) << 32 | u64::from(x ^ seed))
                        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    image::Rgba([(h >> 40) as u8, (h >> 48) as u8, (h >> 56) as u8, 255])
                })
            };
            let (a, b, c) = (tile(4096, 1), tile(4096, 2), tile(1024, 3));
            let expected = |image: &RgbaImage| {
                cpu_chain_on_the_gpu_kernel(&device, &queue, kernel, image, levels(image.width()))
            };
            let (want_a, want_b, want_c) = (expected(&a), expected(&b), expected(&c));
            let later = || Instant::now() + Duration::from_secs(60);
            let begin = |p: &mut WgpuTileProcessor, image: &RgbaImage, deadline: Instant| {
                let len = crate::dds::layout::chain_len(
                    image.width(),
                    image.height(),
                    levels(image.width()) as u32,
                    DdsFormat::BC1,
                );
                let tile = PipelinedProcessor::begin(
                    p,
                    image,
                    DdsFormat::BC1,
                    levels(image.width()),
                    len,
                    deadline,
                    &mut GpuTileTiming::default(),
                )
                .expect("the tile begins");
                (tile, len)
            };
            let finish = |p: &mut WgpuTileProcessor,
                          (tile, len): (WgpuTile, usize),
                          _image: &RgbaImage,
                          deadline: Instant| {
                let mut payload = vec![0; len];
                // The processor drops the image it is given: no clone, which
                // would delay a late tile's poll past its work.
                PipelinedProcessor::finish(
                    p,
                    tile,
                    RgbaImage::new(1, 1),
                    deadline,
                    &mut GpuTileTiming::default(),
                    &mut payload,
                )
                .map(|()| payload)
            };

            // Two in flight, finished in order.
            let first = begin(&mut processor, &a, later());
            let second = begin(&mut processor, &b, later());
            assert_eq!(
                (first.0.set, second.0.set),
                (0, 1),
                "{kernel:?}: a set each"
            );
            assert!(
                finish(&mut processor, first, &a, later()).unwrap() == want_a,
                "{kernel:?}: a"
            );
            assert!(
                finish(&mut processor, second, &b, later()).unwrap() == want_b,
                "{kernel:?}: b"
            );

            // A smaller tile on the first set, the second abandoned.
            let small = begin(&mut processor, &c, later());
            let dropped = begin(&mut processor, &a, later());
            PipelinedProcessor::abandon(&mut processor, dropped.0);
            assert!(
                finish(&mut processor, small, &c, later()).unwrap() == want_c,
                "{kernel:?}: c"
            );
            let again = begin(&mut processor, &b, later());
            let behind = begin(&mut processor, &a, later());
            assert!(
                finish(&mut processor, again, &b, later()).unwrap() == want_b,
                "{kernel:?}: b again"
            );
            assert!(
                finish(&mut processor, behind, &a, later()).unwrap() == want_a,
                "{kernel:?}: a on fresh resources"
            );

            // Late, with another in flight: the late one fails alone. (Finished
            // at once after its begin, so its poll times out before its work is
            // done; the loop finishes in order, the processor need not.)
            let other = begin(&mut processor, &b, later());
            let late = begin(&mut processor, &a, Instant::now());
            let failed = finish(&mut processor, late, &a, Instant::now());
            assert!(
                failed
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains("timed out")),
                "{kernel:?}: the late tile times out: {:?}",
                failed.map(|p| p.len())
            );
            assert!(
                finish(&mut processor, other, &b, later()).unwrap() == want_b,
                "{kernel:?}: the other tile"
            );
            for (image, want) in [(&a, &want_a), (&c, &want_c), (&b, &want_b)] {
                let tile = begin(&mut processor, image, later());
                assert!(
                    finish(&mut processor, tile, image, later()).unwrap() == *want,
                    "{kernel:?}: after"
                );
            }
        }
    }

    // =========================================================================
    // The start trial (#475, #484)
    // =========================================================================

    /// A processor with both BC1 kernels: tiles take 12 ms with
    /// `block_compression` and 30 ms with `fit_refine` on `clock`. It records
    /// the kernel of every tile it runs, can hold its first tile at a gate,
    /// report that it reached it, and fail every tile.
    struct KernelClock {
        clock: FakeClock,
        kernel: Bc1Kernel,
        ran: Arc<std::sync::Mutex<Vec<Bc1Kernel>>>,
        gate: Option<std::sync::mpsc::Receiver<()>>,
        reached: Option<mpsc::UnboundedSender<()>>,
        /// Every tile fails.
        fail: bool,
        /// Every tile of this kernel fails.
        fail_kernel: Option<Bc1Kernel>,
        /// Every tile panics.
        panic: bool,
        /// Every tile takes this long, whatever its kernel.
        took: Option<Duration>,
        /// The first tile after a kernel is chosen takes 100 ms more.
        slow_first: bool,
        fresh: bool,
        /// Whether this unit's load read ready at each tile.
        ready_at_each: Option<ReadyAtEach>,
    }

    /// A unit's load, and whether it read ready at each tile.
    type ReadyAtEach = (Arc<GpuUnitLoad>, Arc<std::sync::Mutex<Vec<bool>>>);

    impl KernelClock {
        fn new(clock: &FakeClock) -> Self {
            Self {
                clock: clock.clone(),
                kernel: Bc1Kernel::FitRefine,
                ran: Arc::default(),
                gate: None,
                reached: None,
                fail: false,
                fail_kernel: None,
                panic: false,
                took: None,
                slow_first: false,
                fresh: true,
                ready_at_each: None,
            }
        }
    }

    impl TileProcessor for KernelClock {
        fn process(
            &mut self,
            _image: RgbaImage,
            _format: DdsFormat,
            _levels: usize,
            _deadline: Instant,
            _timing: &mut GpuTileTiming,
            _payload: &mut [u8],
        ) -> Result<(), DdsError> {
            if let Some(reached) = self.reached.take() {
                let _ = reached.send(());
            }
            if let Some((load, seen)) = &self.ready_at_each {
                seen.lock().unwrap().push(load.is_ready());
            }
            if let Some(gate) = &self.gate {
                let _ = gate.recv();
            }
            let mut took = self.took.unwrap_or_else(|| {
                Duration::from_millis(match self.kernel {
                    Bc1Kernel::BlockCompression => 12,
                    Bc1Kernel::FitRefine => 30,
                })
            });
            if self.slow_first && std::mem::take(&mut self.fresh) {
                took += Duration::from_millis(100);
            }
            self.clock.advance(took);
            assert!(!self.panic, "test: the kernel panicked");
            if self.fail || self.fail_kernel == Some(self.kernel) {
                return Err(DdsError::CompressionFailed(
                    "test: the kernel failed".into(),
                ));
            }
            self.ran.lock().unwrap().push(self.kernel);
            Ok(())
        }

        fn kernels(&self) -> Vec<Bc1Kernel> {
            Bc1Kernel::ALL.to_vec()
        }

        fn use_kernel(&mut self, kernel: Bc1Kernel) {
            self.kernel = kernel;
            self.fresh = true;
        }
    }

    /// The worker loop around `processor` with a start trial of `runs` timed
    /// tiles of an 8 x 8 tile, publishing to `load`.
    fn spawn_trial<P: PipelinedProcessor + 'static>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: CancellationToken,
        health: SharedGpuHealth,
        clock: &FakeClock,
        load: &Arc<GpuUnitLoad>,
        runs: usize,
    ) -> GpuWorkerHandle {
        try_spawn_unit_worker(
            processor,
            queues,
            shutdown,
            health,
            RULE,
            clock.shared(),
            UnitWorker {
                load: Arc::clone(load),
                trial: Some(StartTrial {
                    tile: TrialTile::new(8),
                    runs,
                }),
                ..UnitWorker::detached()
            },
        )
        .expect("the OS starts the GPU worker's thread")
    }

    /// Each kernel runs one untimed tile (slow here, 100 ms more) and `runs`
    /// timed ones; the faster, `block_compression`, is kept although
    /// `fit_refine` ran last, and its median seeds `L` and `P`. Catches: the
    /// faster kernel not switched back to, the warm-up counted (with one
    /// timed run it would be the upper median), the figures not seeded.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_start_trial_keeps_the_faster_kernel_and_seeds_the_figures() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let processor = KernelClock {
            slow_first: true,
            ..KernelClock::new(&clock)
        };
        let ran = Arc::clone(&processor.ran);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let worker = spawn_trial(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
            &load,
            1,
        );
        waits_for("the trial ends", || load.is_ready()).await;
        let ms = Duration::from_millis;
        assert_eq!(load.latency.get(), Some(ms(12)));
        assert_eq!(load.period.get(), Some(ms(12)), "P starts at L");
        let mut expected = vec![Bc1Kernel::BlockCompression; 2];
        expected.extend([Bc1Kernel::FitRefine; 2]);
        assert_eq!(*ran.lock().unwrap(), expected);

        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        assert_eq!(
            ran.lock().unwrap().last(),
            Some(&Bc1Kernel::BlockCompression),
            "the first real tile runs on the kernel kept"
        );
        drop(tx);
        loop_ends(worker).await;
    }

    /// The worker lets go of the trial tile once its trial ends: 64 MiB at
    /// 4096 are not kept for the session (final review). Catches: the trial
    /// left in the worker's `UnitWorker`.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_trial_tile_is_released_when_the_trial_ends() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let tile = TrialTile::new(8);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let worker = try_spawn_unit_worker(
            KernelClock::new(&clock),
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            RULE,
            clock.shared(),
            UnitWorker {
                load: Arc::clone(&load),
                trial: Some(StartTrial {
                    tile: tile.clone(),
                    runs: 1,
                }),
                ..UnitWorker::detached()
            },
        )
        .expect("the OS starts the GPU worker's thread");
        waits_for("the trial ends", || load.is_ready()).await;
        waits_for("the worker lets go of the tile", || tile.holders() == 1).await;
        drop(tx);
        loop_ends(worker).await;
    }

    /// A GPU is starting until its trial ends, and a tile queued meanwhile
    /// waits for it. Catches: a unit marked ready before its trial, a
    /// request taken before the trial ends.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_unit_is_starting_until_its_trial_ends_and_its_tiles_wait() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let (open, gate) = std::sync::mpsc::channel();
        let (reached_tx, mut reached) = mpsc::unbounded_channel();
        let processor = KernelClock {
            gate: Some(gate),
            reached: Some(reached_tx),
            ..KernelClock::new(&clock)
        };
        let ran = Arc::clone(&processor.ran);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let worker = spawn_trial(
            processor,
            rx,
            CancellationToken::new(),
            SharedGpuHealth::new(),
            &clock,
            &load,
            1,
        );
        let mut reply = one(&tx, &clock, 4);
        tokio::time::timeout(GUARD, reached.recv())
            .await
            .expect("the trial reaches its first tile");
        assert!(!load.is_ready(), "starting while the trial runs");
        assert!(reply.try_recv().is_err(), "no tile before the trial ends");
        drop(open);
        processed(reply_of(reply).await).0.unwrap();
        assert!(load.is_ready());
        let mut expected = vec![Bc1Kernel::BlockCompression; 2];
        expected.extend([Bc1Kernel::FitRefine; 2]);
        expected.push(Bc1Kernel::BlockCompression);
        assert_eq!(
            *ran.lock().unwrap(),
            expected,
            "every trial tile, then the real tile on the kernel kept"
        );
        drop(tx);
        loop_ends(worker).await;
    }

    /// A trial whose tiles fail fails the GPU, hands the queue back, and
    /// never marks the unit ready.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_failed_start_trial_fails_the_gpu_and_hands_its_tiles_back() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let health = SharedGpuHealth::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = reserved(&clock, &load, 4);
        tx.try_send(req).unwrap();
        let processor = KernelClock {
            fail: true,
            ..KernelClock::new(&clock)
        };
        let worker = spawn_trial(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
            &load,
            2,
        );
        let reply = reply_of(reply).await;
        assert_eq!(load.waiting(GpuLane::Demand), 0, "its place is released");
        let (image, reason) = returned(reply);
        assert_eq!(image.width(), 4);
        assert!(reason.starts_with("GPU start trial failed: "), "{reason}");
        assert!(health.is_failed());
        loop_ends(worker).await;
        assert!(!load.is_ready());
    }

    /// A shutdown during the trial ends the worker before any tile and
    /// fails what is queued, as a shutdown always has; the GPU is not failed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_during_the_start_trial_fails_the_queue() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let (open, gate) = std::sync::mpsc::channel();
        let (reached_tx, mut reached) = mpsc::unbounded_channel();
        let processor = KernelClock {
            gate: Some(gate),
            reached: Some(reached_tx),
            ..KernelClock::new(&clock)
        };
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = reserved(&clock, &load, 4);
        tx.try_send(req).unwrap();
        let worker = spawn_trial(
            processor,
            rx,
            shutdown.clone(),
            health.clone(),
            &clock,
            &load,
            2,
        );
        tokio::time::timeout(GUARD, reached.recv())
            .await
            .expect("the trial reaches its first tile");
        shutdown.cancel();
        drop(open);
        let reply = reply_of(reply).await;
        assert_eq!(load.waiting(GpuLane::Demand), 0, "its place is released");
        let (result, _) = processed(reply);
        assert_eq!(
            error_text(&result),
            "Compression failed: GPU worker shut down"
        );
        assert!(!health.is_failed());
        loop_ends(worker).await;
    }

    /// A trial on `processor` with `runs` timed tiles, one request queued:
    /// the worker's end, the request's answer and the probe of its drop.
    async fn failed_trial(
        processor: KernelClock,
        runs: usize,
    ) -> (
        SharedGpuHealth,
        Arc<GpuUnitLoad>,
        (RgbaImage, String),
        Probe,
    ) {
        let clock = processor.clock.clone();
        let load = Arc::new(GpuUnitLoad::new());
        let health = SharedGpuHealth::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (req, reply) = reserved(&clock, &load, 4);
        tx.try_send(req).unwrap();
        let (processor, probe) = released(processor);
        let worker = spawn_trial(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
            &load,
            runs,
        );
        let reply = reply_of(reply).await;
        assert_eq!(load.waiting(GpuLane::Demand), 0, "its place is released");
        let handed = returned(reply);
        loop_ends(worker).await;
        (health, load, handed, probe)
    }

    /// A trial tile that runs late, failing or not, fails the GPU with the
    /// deadline named and leaves the processor undropped: its drop would
    /// wait for a GPU that may never finish. Catches: the lateness checked
    /// after the error, and a hung GPU's processor dropped.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_late_trial_tile_fails_the_gpu_and_leaves_the_processor_undropped() {
        for fail in [false, true] {
            let clock = FakeClock::new();
            let processor = KernelClock {
                took: Some(LATE),
                fail,
                ..KernelClock::new(&clock)
            };
            let (health, load, (image, reason), probe) = failed_trial(processor, 1).await;
            assert_eq!(image.width(), 4);
            assert!(
                reason.starts_with("GPU start trial failed: ") && reason.contains("deadline"),
                "{reason}"
            );
            assert!(health.is_failed());
            assert!(!load.is_ready());
            assert!(!probe.dropped(), "fail = {fail}: the processor was dropped");
        }
    }

    /// A trial with no timed tile has no figures: the GPU fails, never
    /// ready, rather than serve without `L` and `P`.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_start_trial_that_times_nothing_fails_the_gpu() {
        let clock = FakeClock::new();
        let (health, load, (_, reason), probe) = failed_trial(KernelClock::new(&clock), 0).await;
        assert!(reason.starts_with("GPU start trial failed: "), "{reason}");
        assert!(reason.contains("timed no tile"), "{reason}");
        assert!(health.is_failed());
        assert!(!load.is_ready());
        assert_eq!(load.latency.get(), None);
        assert!(probe.dropped(), "an in-time failure releases the processor");
    }

    /// A panic in the trial fails the GPU, hands the queue back and leaves
    /// the processor undropped, as a panic in the loop does.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_panic_in_the_start_trial_fails_the_gpu_and_leaves_the_processor_undropped() {
        let clock = FakeClock::new();
        let processor = KernelClock {
            panic: true,
            ..KernelClock::new(&clock)
        };
        let (health, load, (image, reason), probe) = failed_trial(processor, 1).await;
        assert_eq!(image.width(), 4);
        assert!(reason.starts_with("GPU start trial panicked: "), "{reason}");
        assert!(health.is_failed());
        assert!(!load.is_ready());
        assert!(!probe.dropped(), "the processor was dropped");
    }

    /// A kernel that errors in time is left out with a warning and the
    /// other is kept: the GPU is ready on its figures.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_kernel_that_errors_in_the_start_trial_is_left_out() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let health = SharedGpuHealth::new();
        let processor = KernelClock {
            fail_kernel: Some(Bc1Kernel::BlockCompression),
            ..KernelClock::new(&clock)
        };
        let ran = Arc::clone(&processor.ran);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let worker = spawn_trial(
            processor,
            rx,
            CancellationToken::new(),
            health.clone(),
            &clock,
            &load,
            2,
        );
        waits_for("the trial ends", || load.is_ready()).await;
        assert!(!health.is_failed());
        assert_eq!(load.latency.get(), Some(Duration::from_millis(30)));
        processed(reply_of(one(&tx, &clock, 4)).await).0.unwrap();
        assert_eq!(
            ran.lock().unwrap().last(),
            Some(&Bc1Kernel::FitRefine),
            "the kernel that ran is kept"
        );
        drop(tx);
        loop_ends(worker).await;
    }

    /// The start trial on the production processor: both kernels timed,
    /// the faster kept. Run with
    /// `cargo test -p xearthlayer --features external-tests --lib the_start_trial_runs_on_the_gpu -- --test-threads=4`.
    #[test]
    #[cfg_attr(
        not(feature = "external-tests"),
        ignore = "external test, needs a GPU: make test-external"
    )]
    fn the_start_trial_runs_on_the_gpu() {
        let Some((device, queue)) = gpu_resources_or_skip() else {
            return;
        };
        let mut processor = WgpuTileProcessor::new(device, queue, Bc1Kernel::default());
        let trial = StartTrial {
            tile: TrialTile::new(1024),
            runs: 2,
        };
        let report = run_start_trial(
            &mut processor,
            &trial,
            HangRule::default(),
            &SystemClock,
            &CancellationToken::new(),
        )
        .expect("the trial runs");
        assert_eq!(report.runs.len(), 2);
        assert!(report.runs.iter().all(|run| run.median > Duration::ZERO));
        eprintln!("{report:?}");
    }

    // =========================================================================
    // Level 0 from the caller (#486)
    // =========================================================================

    /// A slotted worker and a channel on its slots.
    fn slotted(
        clock: &FakeClock,
    ) -> (
        GpuEncoderChannel,
        GpuWorkerHandle,
        Arc<std::sync::Mutex<Vec<Level0>>>,
        Arc<crate::dds::gpu_upload::UploadSlots>,
        SharedGpuHealth,
    ) {
        let (channel, worker, seen, slots, health, _) =
            slotted_with(clock, SlottedProcessor::new());
        (channel, worker, seen, slots, health)
    }

    /// [`slotted`] around `processor`, and the worker's shutdown token.
    fn slotted_with(
        clock: &FakeClock,
        processor: SlottedProcessor,
    ) -> (
        GpuEncoderChannel,
        GpuWorkerHandle,
        Arc<std::sync::Mutex<Vec<Level0>>>,
        Arc<crate::dds::gpu_upload::UploadSlots>,
        SharedGpuHealth,
        CancellationToken,
    ) {
        let seen = processor.seen();
        let slots = processor.upload_slots().expect("slotted");
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let worker = spawn_with(processor, rx, shutdown.clone(), health.clone(), clock);
        let channel = GpuEncoderChannel::new(tx, health.clone(), shutdown.clone())
            .with_clock(clock.shared())
            .with_upload_slots(Some(Arc::clone(&slots)));
        (channel, worker, seen, slots, health, shutdown)
    }

    async fn claimed(channel: &GpuEncoderChannel) -> crate::dds::gpu_upload::SlotClaim {
        match tokio::time::timeout(GUARD, channel.claim_slot(&CancellationToken::new()))
            .await
            .expect("a slot within the guard")
        {
            SlotOutcome::Claimed(slot) => slot,
            other => panic!("expected a slot, got {other:?}"),
        }
    }

    fn with_slot(slot: crate::dds::gpu_upload::SlotClaim) -> RequestExtras {
        RequestExtras {
            slot: Some(slot),
            ..RequestExtras::default()
        }
    }

    /// The caller's write reaches the processor, which only begins the tile.
    /// Catches: the slot not carried by the request, or the worker writing
    /// level 0 itself when a slot came with it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_caller_writes_level_0_and_the_worker_only_submits() {
        let clock = FakeClock::new();
        let (channel, worker, seen, _slots, _) = slotted(&clock);
        let image = varied(8, 4);
        let slot = claimed(&channel).await;
        slot.write(&image).unwrap();
        let outcome = channel
            .submit_tile(
                image,
                DdsFormat::BC1,
                1,
                file(8, 4, 1),
                CancellationToken::new(),
                with_slot(slot),
            )
            .await
            .map(answered)
            .unwrap();
        assert!(matches!(outcome, TileEnd::Encoded(_)), "{outcome:?}");
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Level0::Caller { matches: true }]
        );
        drop(channel);
        loop_ends(worker).await;
    }

    #[tokio::test]
    async fn a_channel_without_slots_says_so() {
        let (tx, _rx) = mpsc::channel(CHANNEL_CAPACITY);
        let outcome = handle(tx).claim_slot(&CancellationToken::new()).await;
        assert!(matches!(outcome, SlotOutcome::NoSlots), "{outcome:?}");
    }

    /// The queue-age valve runs from the slot claim, and a tile handed back
    /// frees its slot before its caller hears. Catches: the wait timed from
    /// the send (the tile would be encoded), a slot kept by a handed-back
    /// request.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_that_waited_out_frees_its_slot() {
        let clock = FakeClock::new();
        let (channel, worker, seen, slots, _) = slotted(&clock);
        let image = varied(8, 4);
        let slot = claimed(&channel).await;
        slot.write(&image).unwrap();
        clock.advance(LATE);
        let outcome = channel
            .submit_tile(
                image,
                DdsFormat::BC1,
                1,
                file(8, 4, 1),
                CancellationToken::new(),
                with_slot(slot),
            )
            .await
            .map(answered)
            .unwrap();
        assert!(
            matches!(
                outcome,
                TileEnd::Cpu {
                    why: CpuWhy::HandedBack(_),
                    ..
                }
            ),
            "{outcome:?}"
        );
        assert!(seen.lock().unwrap().is_empty(), "never begun");
        assert_eq!(slots.states(), vec!["free", "free"]);
        drop(channel);
        loop_ends(worker).await;
    }

    /// A GPU that fails closes its slots: a caller waiting for one is
    /// refused with the reason. Catches: the loop ending without closing its
    /// slots (the caller would wait for good).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_failed_gpu_refuses_the_callers_waiting_for_a_slot() {
        let clock = FakeClock::new();
        let (channel, worker, _, _slots, health) = slotted(&clock);
        let _a = claimed(&channel).await;
        let _b = claimed(&channel).await;
        let cancel = CancellationToken::new();
        let mut third = Box::pin(channel.claim_slot(&cancel));
        assert!(futures::poll!(&mut third).is_pending());
        health.fail("test: the device was lost");
        let outcome = tokio::time::timeout(GUARD, third).await.expect("answered");
        assert!(
            matches!(&outcome, SlotOutcome::Refused(r) if r == "test: the device was lost"),
            "{outcome:?}"
        );
        assert!(matches!(
            channel.claim_slot(&cancel).await,
            SlotOutcome::Refused(_)
        ));
        loop_ends(worker).await;
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_cancel_while_waiting_for_a_slot_leaves() {
        let clock = FakeClock::new();
        let (channel, worker, _, _slots, _) = slotted(&clock);
        let a = claimed(&channel).await;
        let _b = claimed(&channel).await;
        let cancel = CancellationToken::new();
        let mut third = Box::pin(channel.claim_slot(&cancel));
        assert!(futures::poll!(&mut third).is_pending());
        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, third).await.expect("answered");
        assert!(matches!(outcome, SlotOutcome::Cancelled), "{outcome:?}");
        // The slot the cancelled caller was waiting for is not lost.
        drop(a);
        let _again = claimed(&channel).await;
        drop(channel);
        loop_ends(worker).await;
    }
    /// A worker that unwinds fails its GPU and answers the callers waiting
    /// for a slot with it. Catches: a worker gone leaving the GPU healthy
    /// for the session, callers refused at `claim_slot` never sending and so
    /// never failing it.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_worker_that_unwinds_fails_its_gpu() {
        let clock = FakeClock::new();
        let advance = clock.clone();
        let (processor, entered, release) = SlottedProcessor::new()
            .abandon_panics()
            .on_finish(move || advance.advance(LATE))
            .gate_first_begin();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let raw = tx.clone();
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let slots = processor.upload_slots().expect("slotted");
        let mut worker = spawn_with(processor, rx, shutdown.clone(), health.clone(), &clock);
        let on_slots = |sender, shutdown| {
            GpuEncoderChannel::new(sender, health.clone(), shutdown)
                .with_clock(clock.shared())
                .with_upload_slots(Some(Arc::clone(&slots)))
        };
        // The prefetch lane's handle on the same slots: its callers wait
        // for a slot with no deadline.
        let prefetch = on_slots(raw.clone(), shutdown.clone()).on_lane(GpuLane::Prefetch);
        let channel = Arc::new(on_slots(tx, shutdown));
        let mut tiles = Vec::new();
        for n in 0..2 {
            let slot = claimed(&channel).await;
            let image = varied(8, 4);
            slot.write(&image).unwrap();
            let sender = Arc::clone(&channel);
            tiles.push(tokio::spawn(async move {
                let _ = sender
                    .submit_tile(
                        image,
                        DdsFormat::BC1,
                        1,
                        file(8, 4, 1),
                        CancellationToken::new(),
                        with_slot(slot),
                    )
                    .await;
            }));
            if n == 0 {
                // The first tile is in `begin`, held.
                waits_for("the first begin", || entered.try_recv().is_ok()).await;
            }
        }
        // The second request is buffered: the worker begins it beside the
        // first once the first begin returns.
        waits_for("the second request buffered", || {
            raw.capacity() < CHANNEL_CAPACITY
        })
        .await;
        let cancel = CancellationToken::new();
        // The first tile's finish frees its slot for the third caller; the
        // fourth is still waiting when the worker unwinds in `abandon`.
        // Prefetch callers: they have no deadline, so the valve does not
        // answer them when the late tile's slot is freed.
        let mut third = Box::pin(prefetch.claim_slot(&cancel));
        assert!(futures::poll!(&mut third).is_pending());
        let mut fourth = Box::pin(prefetch.claim_slot(&cancel));
        assert!(futures::poll!(&mut fourth).is_pending());
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(GUARD, fourth).await.expect("answered");
        assert!(matches!(outcome, SlotOutcome::Refused(_)), "{outcome:?}");
        assert!(health.failure().is_some(), "the GPU is failed");
        let ended = worker.wait(GUARD).await.expect("the worker ended");
        assert!(ended.is_err(), "the worker unwound");
        for tile in tiles {
            tile.abort();
        }
    }

    /// A shutdown answers a caller waiting for a slot with the shutdown,
    /// and does not fail the GPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_refuses_the_callers_waiting_for_a_slot() {
        let clock = FakeClock::new();
        let (channel, worker, _, _slots, health, shutdown) =
            slotted_with(&clock, SlottedProcessor::new());
        let _a = claimed(&channel).await;
        let _b = claimed(&channel).await;
        let cancel = CancellationToken::new();
        let mut third = Box::pin(channel.claim_slot(&cancel));
        assert!(futures::poll!(&mut third).is_pending());
        shutdown.cancel();
        let outcome = tokio::time::timeout(GUARD, third).await.expect("answered");
        assert!(
            matches!(&outcome, SlotOutcome::Refused(r) if r == "GPU worker shut down"),
            "{outcome:?}"
        );
        assert!(health.failure().is_none());
        loop_ends(worker).await;
    }

    /// Slots that cannot be made fail the GPU before any tile: a caller is
    /// refused with it, and the processor, which can be asked nothing more
    /// of, is dropped. Catches: the abandon flags of the two endings swapped.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn slots_that_cannot_be_published_fail_the_gpu() {
        use crate::dds::gpu_upload::test_slots::Publishing;
        let clock = FakeClock::new();
        let processor = SlottedProcessor::new().publishing(Publishing::Fails);
        let dropped = processor.dropped();
        let (channel, worker, _, _slots, health, _) = slotted_with(&clock, processor);
        let outcome = channel.claim_slot(&CancellationToken::new()).await;
        assert!(
            matches!(&outcome, SlotOutcome::Refused(r)
                if r.starts_with("GPU upload slots could not be made")),
            "{outcome:?}"
        );
        assert!(health
            .failure()
            .is_some_and(|r| r.starts_with("GPU upload slots could not be made")));
        loop_ends(worker).await;
        assert!(dropped.load(Ordering::SeqCst), "dropped, not leaked");
    }

    /// Slots whose publishing panics fail the GPU and leave the processor
    /// undropped: nothing is known of its device.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn slots_whose_publishing_panics_fail_the_gpu_and_leak_it() {
        use crate::dds::gpu_upload::test_slots::Publishing;
        let clock = FakeClock::new();
        let processor = SlottedProcessor::new().publishing(Publishing::Panics);
        let dropped = processor.dropped();
        let (channel, worker, _, _slots, health, _) = slotted_with(&clock, processor);
        let outcome = channel.claim_slot(&CancellationToken::new()).await;
        assert!(
            matches!(&outcome, SlotOutcome::Refused(r)
                if r.starts_with("GPU upload slots panicked")),
            "{outcome:?}"
        );
        assert!(health
            .failure()
            .is_some_and(|r| r.starts_with("GPU upload slots panicked")));
        loop_ends(worker).await;
        assert!(!dropped.load(Ordering::SeqCst), "leaked, not dropped");
    }

    // =========================================================================
    // Prefetch written one tile ahead, on loan to demand (#486)
    // =========================================================================

    /// A GPU unit on the real loop around a [`SlottedProcessor`] whose
    /// finishes are gated.
    struct GatedUnit {
        unit: GpuUnit,
        worker: GpuWorkerHandle,
        slots: Arc<crate::dds::gpu_upload::UploadSlots>,
        /// What each slot was last written with.
        targets: [Arc<crate::dds::gpu_upload::test_slots::VecTarget>; 2],
        steps: Arc<std::sync::Mutex<Vec<Step>>>,
        health: SharedGpuHealth,
        shutdown: CancellationToken,
    }

    /// Lets one finish through per message; dropped, every finish passes.
    type Open = std::sync::mpsc::Sender<()>;

    /// The width of each tile as its finish reaches the gate: the tile is
    /// in flight until the gate opens.
    type Finishing = mpsc::UnboundedReceiver<u32>;

    impl GatedUnit {
        async fn start(clock: &FakeClock) -> (Self, Open, Finishing) {
            Self::start_with(clock, SlottedProcessor::new()).await
        }

        /// [`start`](Self::start) around `processor`.
        async fn start_with(
            clock: &FakeClock,
            processor: SlottedProcessor,
        ) -> (Self, Open, Finishing) {
            let (processor, open, finishing) = processor.gate_finishes();
            let targets = processor.targets();
            let steps = processor.steps();
            let slots = processor.upload_slots().expect("slotted");
            let health = SharedGpuHealth::new();
            let shutdown = CancellationToken::new();
            let spec = UnitSpec::new(test_adapter()).with_clock(clock.shared());
            let (unit, worker) =
                start_gpu_unit(processor, spec, shutdown.clone(), health.clone()).unwrap();
            waits_for("the unit is ready", || unit.load.is_ready()).await;
            // The worker has looked, found nothing and waits: whatever it
            // does next, it was woken for.
            waits_for("the worker is idle", || {
                unit.load.idles.load(Ordering::SeqCst) > 0
            })
            .await;
            let rig = Self {
                unit,
                worker,
                slots,
                targets,
                steps,
                health,
                shutdown,
            };
            (rig, open, finishing)
        }

        fn steps(&self) -> Vec<Step> {
            self.steps.lock().unwrap().clone()
        }

        /// How many times the worker found nothing to take and waited.
        fn idles(&self) -> usize {
            self.unit.load.idles.load(Ordering::SeqCst)
        }

        /// The worker's end, after `stop` or a failure.
        async fn ends(mut self) {
            self.worker
                .wait(GUARD)
                .await
                .expect("the worker loop ended within the guard")
                .expect("the worker loop itself never panics");
        }
    }

    /// A tile of `width` on `channel`'s lane: its slot claimed and written,
    /// its request sent (the future polled once). The reply is the future's.
    ///
    /// Only while the gate is shut, so that the worker cannot answer. It
    /// runs on a thread of its own: with the gate dropped it can take,
    /// encode and answer the request between the send and that one poll's
    /// look at the reply, and the tile is answered on its first poll with
    /// nothing wrong (#539). With the gate dropped, the caller awaits
    /// [`to_send`] instead.
    async fn sent(
        channel: &GpuEncoderChannel,
        width: u32,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        let slot = claimed(channel).await;
        sent_with(channel, width, slot, CancellationToken::new())
    }

    /// [`sent`] with a slot already claimed, for a job whose token is
    /// `cancel`.
    fn sent_with(
        channel: &GpuEncoderChannel,
        width: u32,
        slot: crate::dds::gpu_upload::SlotClaim,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        let mut tile = submit_slotted(channel, width, slot, cancel);
        assert!(
            futures::FutureExt::now_or_never(&mut tile).is_none(),
            "tile {width} is sent and waits for its reply"
        );
        tile
    }

    /// [`sent`] for a rig whose gate is dropped: the tile's slot claimed and
    /// written, its request not yet sent. The caller's await sends it and
    /// takes the answer, whenever the worker gives it.
    async fn to_send(
        channel: &GpuEncoderChannel,
        width: u32,
    ) -> futures::future::BoxFuture<'_, Result<TileEnd, DdsError>> {
        let slot = claimed(channel).await;
        submit_slotted(channel, width, slot, CancellationToken::new())
    }

    async fn encoded_within_the_guard(
        name: &str,
        tile: futures::future::BoxFuture<'_, Result<TileEnd, DdsError>>,
    ) {
        let outcome = tokio::time::timeout(GUARD, tile)
            .await
            .unwrap_or_else(|_| panic!("{name}: no answer within the guard"));
        assert!(
            matches!(outcome, Ok(TileEnd::Encoded(_))),
            "{name}: {outcome:?}"
        );
    }

    /// A prefetch stream alone (finding A1): tile 8's slot is claimed and
    /// written while tile 4 is in flight, a third caller waits (one tile
    /// written ahead, no more), tile 8 is begun the moment tile 4 finishes
    /// without the worker going idle between them, and two prefetch tiles
    /// are never in flight together. Catches: prefetch held to one slot
    /// (the GPU idles through each tile's write), two prefetch tiles in the
    /// processor, and a written tile that waits for a wake-up.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_next_prefetch_tile_is_written_while_one_is_in_flight() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let prefetch = rig.unit.channel(GpuLane::Prefetch);

        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let tile8 = sent(prefetch, 8).await;
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "prefetch sent"]);
        let cancel = CancellationToken::new();
        let mut third = Box::pin(prefetch.claim_slot(&cancel));
        assert!(
            futures::poll!(&mut third).is_pending(),
            "one prefetch tile is written ahead, not two"
        );
        assert_eq!(rig.steps(), [Begin(4)], "tile 8 is not in flight with it");

        let idles = rig.idles();
        open.send(()).unwrap();
        assert_eq!(next_start(&mut finishing).await, 8, "tile 8 in flight");
        assert_eq!(rig.steps(), [Begin(4), Finish(4), Begin(8)]);
        assert_eq!(rig.idles(), idles, "begun without the worker going idle");

        // Tile 8 begun makes room for the next prefetch claim: tile 4's slot.
        let slot = match tokio::time::timeout(GUARD, third).await.expect("served") {
            SlotOutcome::Claimed(slot) => slot,
            other => panic!("expected a slot, got {other:?}"),
        };
        assert_eq!(slot.index(), 0);
        let tile12 = sent_with(prefetch, 12, slot, CancellationToken::new());
        drop(open);
        for (name, tile) in [("tile 4", tile4), ("tile 8", tile8), ("tile 12", tile12)] {
            encoded_within_the_guard(name, tile).await;
        }
        assert_eq!(
            rig.steps(),
            [
                Begin(4),
                Finish(4),
                Begin(8),
                Finish(8),
                Begin(12),
                Finish(12)
            ]
        );
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.overlapped), (3, 0));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// [`sent_with`] for a prefetch tile that may yield its slot: the
    /// future answers with the tile when it does. Only while the worker
    /// cannot answer it, as for [`sent`]; a yield the worker finds needs no
    /// gate at all.
    fn lent(
        channel: &GpuEncoderChannel,
        width: u32,
        slot: crate::dds::gpu_upload::SlotClaim,
        cancel: CancellationToken,
    ) -> futures::future::BoxFuture<'_, Result<TileOutcome, DdsError>> {
        let mut tile = submit_lending(channel, width, slot, cancel);
        assert!(
            futures::FutureExt::now_or_never(&mut tile).is_none(),
            "tile {width} is sent and waits for its reply"
        );
        tile
    }

    /// The tile a lent request came back as, yielded.
    async fn yielded_within_the_guard(
        name: &str,
        tile: futures::future::BoxFuture<'_, Result<TileOutcome, DdsError>>,
    ) -> YieldedTile {
        let outcome = tokio::time::timeout(GUARD, tile)
            .await
            .unwrap_or_else(|_| panic!("{name}: no answer within the guard"));
        match outcome {
            Ok(TileOutcome::Yielded(tile)) => tile,
            other => panic!("{name}: expected the tile yielded, got {other:?}"),
        }
    }

    /// A slot for a demand tile, on the first poll.
    fn demand_slot_at_once(channel: &GpuEncoderChannel) -> crate::dds::gpu_upload::SlotClaim {
        let token = CancellationToken::new();
        let outcome = futures::FutureExt::now_or_never(channel.claim_slot(&token));
        match outcome {
            Some(SlotOutcome::Claimed(slot)) => slot,
            other => panic!("expected a slot at once, got {other:?}"),
        }
    }

    /// How many of `steps` begin the tile of `width`.
    fn begins(steps: &[Step], width: u32) -> usize {
        steps.iter().filter(|s| **s == Step::Begin(width)).count()
    }

    /// The loan, with the prefetch tile written and sent (#486): one
    /// prefetch tile in flight, one written ahead and queued. A demand
    /// caller gets the queued tile's slot on its first poll, writes while
    /// the first is still in flight, and is begun before the yielded tile.
    /// The yielded tile comes back to its caller once, is counted as
    /// `yielded` (no fallback, no failure), claims again and is encoded on
    /// the GPU, once. Catches: the demand caller waiting for the tile in
    /// flight before it can write; the yielded tile begun all the same, or
    /// begun twice, or sent to the CPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_tile_takes_the_slot_of_the_prefetch_tile_written_ahead() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );

        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let ahead = claimed(prefetch).await;
        let tile8 = lent(prefetch, 8, ahead, CancellationToken::new());
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "prefetch sent"]);

        let slot = demand_slot_at_once(demand);
        assert_eq!(slot.index(), 1, "the slot of the tile written ahead");
        let tile12 = sent_with(demand, 12, slot, CancellationToken::new());
        assert_eq!(
            rig.steps(),
            [Begin(4)],
            "written and sent while tile 4 is in flight"
        );

        open.send(()).unwrap();
        assert_eq!(next_start(&mut finishing).await, 12, "tile 12 in flight");
        assert_eq!(rig.steps(), [Begin(4), Finish(4), Begin(12)]);
        let yielded = yielded_within_the_guard("tile 8", tile8).await;
        assert_eq!(yielded.image.width(), 8);
        assert_eq!(prefetch.queued(), 0, "its request left the channel");

        // It claims again once the unit has no demand tile: while tile 12
        // is in flight it waits, though a slot is free.
        let cancel = CancellationToken::new();
        let mut again = Box::pin(prefetch.claim_slot(&cancel));
        assert!(futures::poll!(&mut again).is_pending());
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        encoded_within_the_guard("tile 12", tile12).await;
        let slot = match tokio::time::timeout(GUARD, again).await.expect("served") {
            SlotOutcome::Claimed(slot) => slot,
            other => panic!("expected a slot, got {other:?}"),
        };
        // The gate is dropped: the worker may answer before a first poll's
        // look at the reply.
        let tile8 = submit_slotted(prefetch, 8, slot, CancellationToken::new());
        encoded_within_the_guard("tile 8", tile8).await;
        assert_eq!(
            rig.steps(),
            [
                Begin(4),
                Finish(4),
                Begin(12),
                Finish(12),
                Begin(8),
                Finish(8)
            ]
        );
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!(
            (
                sample.tiles(),
                sample.yielded,
                sample.fallback,
                sample.failed
            ),
            (2, 1, 0, 0)
        );
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// The loan, with the prefetch tile still being written: its slot
    /// cannot change hands under the write, so the demand caller waits for
    /// the write only. At its send the prefetch tile gives the slot up,
    /// sends nothing and is answered as yielded; the demand caller writes
    /// while the first prefetch tile is still in flight. Catches: the tile
    /// sent all the same, and the demand caller left waiting for the tile
    /// in flight.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_prefetch_tile_being_written_gives_its_slot_up_at_the_send() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );

        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let writing = claimed(prefetch).await;
        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(demand.claim_slot(&cancel));
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "the slot is under a write"
        );

        // The write ends, and the tile is not sent.
        let outcome = futures::FutureExt::now_or_never(submit_lending(
            prefetch,
            8,
            writing,
            CancellationToken::new(),
        ))
        .expect("answered on the first poll");
        assert!(
            matches!(&outcome, Ok(TileOutcome::Yielded(tile)) if tile.image.width() == 8),
            "{outcome:?}"
        );
        assert_eq!(prefetch.queued(), 0, "nothing was sent");
        let slot = match tokio::time::timeout(GUARD, waiting).await.expect("served") {
            SlotOutcome::Claimed(slot) => slot,
            other => panic!("expected a slot, got {other:?}"),
        };
        assert_eq!(slot.index(), 1);
        let tile12 = sent_with(demand, 12, slot, CancellationToken::new());
        assert_eq!(rig.steps(), [Begin(4)], "while tile 4 is in flight");

        open.send(()).unwrap();
        assert_eq!(next_start(&mut finishing).await, 12);
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        encoded_within_the_guard("tile 12", tile12).await;
        // The unit has no demand tile now: tile 8 claims again.
        let tile8 = to_send(prefetch, 8).await;
        encoded_within_the_guard("tile 8", tile8).await;
        assert_eq!(
            rig.steps(),
            [
                Begin(4),
                Finish(4),
                Begin(12),
                Finish(12),
                Begin(8),
                Finish(8)
            ]
        );
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.yielded, sample.fallback), (2, 1, 0));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A run of five demand tiles with a prefetch tile written ahead, each
    /// demand tile arriving before the one ahead of it is begun. What it
    /// pins: the first takes the written tile's slot, and from then on
    /// demand has both slots in turn, each tile written while the one
    /// before is on the GPU; the prefetch tile, sent through the channel's
    /// one operation, yields once, waits out the run and is encoded once
    /// after it. No slot is ever free in this run, so it says nothing of
    /// what prefetch does with a free one: that is
    /// `a_paced_demand_run_keeps_the_free_slot_and_prefetch_yields_once`.
    /// Catches: demand left with one slot for the whole run (each write
    /// waiting for the tile before to finish).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_run_of_demand_tiles_has_both_slots_and_the_prefetch_tile_yields_once() {
        use Step::Begin;
        const DEMAND: [u32; 5] = [12, 16, 20, 24, 28];
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();

        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &token, &Inline);
        assert!(futures::poll!(&mut tile8).is_pending());
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "prefetch sent"]);

        let first = demand_slot_at_once(demand);
        let mut used = vec![first.index()];
        let mut tiles = vec![sent_with(
            demand,
            DEMAND[0],
            first,
            CancellationToken::new(),
        )];
        let mut next = Box::pin(demand.claim_slot(&token));
        assert!(futures::poll!(&mut next).is_pending());

        open.send(()).unwrap(); // tile 4 finishes
        for k in 1..DEMAND.len() {
            // The tile before is in flight, and this one gets the slot of
            // the tile that finished before that.
            assert_eq!(next_start(&mut finishing).await, DEMAND[k - 1]);
            let slot = match tokio::time::timeout(GUARD, next).await.expect("served") {
                SlotOutcome::Claimed(slot) => slot,
                other => panic!("expected a slot, got {other:?}"),
            };
            used.push(slot.index());
            tiles.push(sent_with(demand, DEMAND[k], slot, CancellationToken::new()));
            assert_eq!(
                rig.steps().last(),
                Some(&Begin(DEMAND[k - 1])),
                "tile {} is written while tile {} is on the GPU",
                DEMAND[k],
                DEMAND[k - 1]
            );
            assert!(
                futures::poll!(&mut tile8).is_pending(),
                "the prefetch tile waits out the run"
            );
            next = Box::pin(demand.claim_slot(&token));
            if k + 1 < DEMAND.len() {
                assert!(futures::poll!(&mut next).is_pending());
            }
            open.send(()).unwrap(); // the tile before finishes
        }
        drop(next);
        assert_eq!(used, [1, 0, 1, 0, 1], "both slots, in turn");

        // The run ends: the prefetch tile claims, is written and sent.
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        for (tile, width) in tiles.into_iter().zip(DEMAND) {
            encoded_within_the_guard(&format!("tile {width}"), tile).await;
        }
        gpu_encoded("tile 8", 8, tile8).await;
        let steps = rig.steps();
        assert_eq!(begins(&steps, 8), 1, "{steps:?}");
        assert_eq!(steps.last(), Some(&Step::Finish(8)), "after the run");
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.yielded, sample.fallback), (2, 1, 0));
        let sample = demand.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.fallback, sample.yielded), (5, 0, 0));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A unit with tile 4 (prefetch) in flight, tile 8 written ahead and
    /// queued, and a demand claim, not sent, that took tile 8's slot: tile
    /// 8's request is void and still queued, the worker being in tile 4's
    /// finish. Returns the demand claim and the futures of tiles 4 and 8.
    async fn with_a_void_request_queued<'a>(
        rig: &'a GatedUnit,
        finishing: &mut Finishing,
        cancel: CancellationToken,
    ) -> (
        crate::dds::gpu_upload::SlotClaim,
        futures::future::BoxFuture<'a, Result<TileEnd, DdsError>>,
        futures::future::BoxFuture<'a, Result<TileOutcome, DdsError>>,
    ) {
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(finishing).await, 4, "tile 4 in flight");
        let ahead = claimed(prefetch).await;
        let tile8 = lent(prefetch, 8, ahead, cancel);
        let demand = demand_slot_at_once(rig.unit.channel(GpuLane::Demand));
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "demand"]);
        assert_eq!(prefetch.queued(), 1, "the void request");
        (demand, tile4, tile8)
    }

    /// A yielded tile waits to claim again as any caller waits for a slot:
    /// its job's cancel ends the wait, and nothing is left behind.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_yielded_tile_whose_job_is_cancelled_while_it_waits_again_leaves() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let (demand, tile4, tile8) =
            with_a_void_request_queued(&rig, &mut finishing, CancellationToken::new()).await;
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        yielded_within_the_guard("tile 8", tile8).await;

        let cancel = CancellationToken::new();
        let mut again = Box::pin(prefetch.claim_slot(&cancel));
        assert!(
            futures::poll!(&mut again).is_pending(),
            "a slot is free, but a demand tile is coming"
        );
        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, again).await.expect("answered");
        assert!(matches!(outcome, SlotOutcome::Cancelled), "{outcome:?}");
        drop(demand);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        assert_eq!(prefetch.queued(), 0);
        assert_eq!(begins(&rig.steps(), 8), 0);
        // The slots are whole: a prefetch tile claims and is encoded.
        encoded_within_the_guard("tile 16", to_send(prefetch, 16).await).await;
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A GPU that fails while a yielded tile waits to claim again refuses
    /// the claim with its failure, as it refuses any: the tile is then the
    /// CPU's.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_gpu_that_fails_refuses_the_yielded_tile_waiting_to_claim_again() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let (demand, tile4, tile8) =
            with_a_void_request_queued(&rig, &mut finishing, CancellationToken::new()).await;
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        yielded_within_the_guard("tile 8", tile8).await;

        let cancel = CancellationToken::new();
        let mut again = Box::pin(prefetch.claim_slot(&cancel));
        assert!(futures::poll!(&mut again).is_pending());
        rig.health.fail("test: the device was lost");
        let outcome = tokio::time::timeout(GUARD, again).await.expect("answered");
        assert!(
            matches!(&outcome, SlotOutcome::Refused(r) if r == "test: the device was lost"),
            "{outcome:?}"
        );
        let slots = Arc::clone(&rig.slots);
        rig.ends().await;
        drop(demand);
        assert_eq!(slots.states(), vec!["gone", "gone"]);
    }

    /// A shutdown with a void request still queued (the worker is in a
    /// tile's finish) fails it once with the queue, and leaves no slot
    /// behind: the void claim frees nothing, least of all the demand
    /// caller's slot.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_fails_a_void_request_once_and_leaks_no_slot() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, tile4, tile8) =
            with_a_void_request_queued(&rig, &mut finishing, CancellationToken::new()).await;

        rig.shutdown.cancel();
        drop(open);
        encoded_within_the_guard("tile 4, begun before the shutdown", tile4).await;
        let outcome = tokio::time::timeout(GUARD, tile8).await.expect("answered");
        let error = outcome.expect_err("failed with the shutdown").to_string();
        assert!(error.contains("GPU worker shut down"), "{error}");
        assert_eq!(begins(&rig.steps(), 8), 0);
        demand
            .write(&RgbaImage::new(4, 4))
            .expect("the demand caller's slot is its own");
        let slots = Arc::clone(&rig.slots);
        rig.ends().await;
        assert_eq!(slots.states(), vec!["gone", "demand"]);
        drop(demand);
        assert_eq!(slots.states(), vec!["gone", "gone"]);
    }

    /// A GPU failed from outside with a void request still queued hands it
    /// back with its image when the queue is drained, once, as any queued
    /// request (#420, #464).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_failed_gpu_hands_back_a_void_request_with_the_queue() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, tile4, tile8) =
            with_a_void_request_queued(&rig, &mut finishing, CancellationToken::new()).await;

        rig.health.fail("test: the device was lost");
        drop(open);
        encoded_within_the_guard("tile 4, finished", tile4).await;
        let outcome = tokio::time::timeout(GUARD, tile8).await.expect("answered");
        match outcome {
            Ok(TileOutcome::Answered(TileEnd::Cpu {
                image,
                why: CpuWhy::HandedBack(reason),
            })) => {
                assert_eq!(
                    (image.width(), reason.as_str()),
                    (8, "test: the device was lost")
                );
            }
            other => panic!("expected the image back, got {other:?}"),
        }
        let slots = Arc::clone(&rig.slots);
        rig.ends().await;
        drop(demand);
        assert_eq!(slots.states(), vec!["gone", "gone"]);
    }

    /// A unit with a demand slot claimed and not sent, and prefetch tile 8
    /// written and queued: the worker holds tile 8. The prefetch slot was
    /// claimed first (no prefetch claim is granted while a demand tile is
    /// coming), and the demand caller found the other slot free, so it
    /// took nothing from tile 8. Returns the demand claim and tile 8's
    /// future.
    ///
    /// The idle worker is woken by the demand claim and looks again before
    /// tile 8 is sent, so tile 8 reaches a worker that already knows a
    /// demand tile is coming: what the tests then see is the hold, not a
    /// tile the worker has not got to yet.
    async fn holding<'a>(
        rig: &'a GatedUnit,
        cancel: CancellationToken,
    ) -> (
        crate::dds::gpu_upload::SlotClaim,
        futures::future::BoxFuture<'a, Result<TileEnd, DdsError>>,
    ) {
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let slot = claimed(prefetch).await;
        let idles = rig.idles();
        let demand = claimed(rig.unit.channel(GpuLane::Demand)).await;
        waits_for("the worker sees the demand tile coming", || {
            rig.idles() > idles
        })
        .await;
        let tile8 = sent_with(prefetch, 8, slot, cancel);
        assert_eq!(rig.slots.states(), vec!["prefetch sent", "demand"]);
        (demand, tile8)
    }

    /// The wake-up when the demand tile never comes: its caller's job is
    /// cancelled before it sends, its claim is dropped, and the worker,
    /// blocked with the prefetch tile held, begins it. Catches: a worker
    /// that waits for a demand request that is no longer coming (the
    /// prefetch tile and its slot would be stuck until the next demand
    /// tile).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_held_prefetch_tile_is_begun_when_the_demand_caller_leaves() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, tile8) = holding(&rig, CancellationToken::new()).await;
        assert!(rig.steps().is_empty(), "tile 8 is held");

        drop(demand);
        assert_eq!(next_start(&mut finishing).await, 8, "woken, and begun");
        drop(open);
        encoded_within_the_guard("tile 8", tile8).await;
        assert_eq!(rig.steps(), [Begin(8), Finish(8)]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A demand caller that stops waiting for a slot (its job cancelled)
    /// leaves nothing behind for prefetch: the prefetch tile being written
    /// is sealed and sent, not given up for a caller that is gone, and the
    /// worker begins it in its turn, holding it for nobody. (Under the
    /// loan a waiting demand caller and a queued prefetch tile never
    /// coexist: the caller takes the tile's slot instead of waiting.)
    /// Catches: a caller that left still counted as waiting.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_caller_that_stops_waiting_holds_no_prefetch_tile_back() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );

        let tile4 = sent(prefetch, 4).await;
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let writing = claimed(prefetch).await;
        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(demand.claim_slot(&cancel));
        assert!(futures::poll!(&mut waiting).is_pending());
        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, waiting)
            .await
            .expect("answered");
        assert!(matches!(outcome, SlotOutcome::Cancelled), "{outcome:?}");

        let tile8 = sent_with(prefetch, 8, writing, CancellationToken::new());
        open.send(()).unwrap();
        assert_eq!(next_start(&mut finishing).await, 8, "begun in its turn");
        drop(open);
        encoded_within_the_guard("tile 4", tile4).await;
        encoded_within_the_guard("tile 8", tile8).await;
        assert_eq!(rig.steps(), [Begin(4), Finish(4), Begin(8), Finish(8)]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A shutdown while a prefetch tile is held answers it once, as any
    /// queued request (#464): the held request never left its channel.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_fails_the_held_prefetch_tile_with_the_queue() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let (demand, tile8) = holding(&rig, CancellationToken::new()).await;

        rig.shutdown.cancel();
        let outcome = tokio::time::timeout(GUARD, tile8).await.expect("answered");
        let error = outcome.expect_err("failed with the shutdown").to_string();
        assert!(error.contains("GPU worker shut down"), "{error}");
        assert!(rig.steps().is_empty(), "never begun");
        let slots = Arc::clone(&rig.slots);
        rig.ends().await;
        drop(demand);
        assert_eq!(slots.states(), vec!["gone", "gone"]);
    }

    /// A GPU failed from outside while a prefetch tile is held hands it
    /// back with its image, as any queued request (#420).
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_failed_gpu_hands_back_the_held_prefetch_tile() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let (_demand, tile8) = holding(&rig, CancellationToken::new()).await;

        rig.health.fail("test: the device was lost");
        let outcome = tokio::time::timeout(GUARD, tile8).await.expect("answered");
        match outcome {
            Ok(TileEnd::Cpu {
                image,
                why: CpuWhy::HandedBack(reason),
            }) => {
                assert_eq!(
                    (image.width(), reason.as_str()),
                    (8, "test: the device was lost")
                );
            }
            other => panic!("expected the image back, got {other:?}"),
        }
        assert!(rig.steps().is_empty(), "never begun");
        rig.ends().await;
    }

    /// A held prefetch tile whose job is cancelled is skipped at once, not
    /// when the hold ends: its caller leaves, its slot is free that
    /// instant, and the worker, woken by the slots, takes the request out
    /// of the channel and drops it with its image and its place, while it
    /// goes on holding prefetch back for the demand tile. Catches: the
    /// request, its slot and its reservation kept in the channel until the
    /// demand tiles pause.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_held_prefetch_tile_whose_job_is_cancelled_is_skipped_at_once() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let cancel = CancellationToken::new();
        let (demand, tile8) = holding(&rig, cancel.clone()).await;
        assert_eq!(prefetch.queued(), 1, "held in its channel");

        cancel.cancel();
        let outcome = tokio::time::timeout(GUARD, tile8).await.expect("answered");
        assert!(matches!(outcome, Ok(TileEnd::Cancelled)), "{outcome:?}");
        assert_eq!(
            rig.slots.states(),
            vec!["free", "demand"],
            "its slot is free as its caller leaves, during the hold"
        );
        waits_for("the worker took the request out of the channel", || {
            prefetch.queued() == 0
        })
        .await;
        assert!(rig.steps().is_empty(), "never begun");
        assert_eq!(rig.slots.states(), vec!["free", "demand"], "still held");
        drop(demand);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // =========================================================================
    // One operation: claim, write, seal, send, and claim again (#475, #486)
    // =========================================================================

    /// The calling thread as the channel's port for the write of level 0:
    /// the work runs at once.
    struct Inline;

    impl BlockingWork for Inline {
        type Error = std::convert::Infallible;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            Box::pin(std::future::ready(Ok(work())))
        }
    }

    /// [`Inline`], the fake clock moved on by the given time first: a write
    /// that takes that long.
    struct Taking(FakeClock, Duration);

    impl BlockingWork for Taking {
        type Error = std::convert::Infallible;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            self.0.advance(self.1);
            Box::pin(std::future::ready(Ok(work())))
        }
    }

    /// A port that cannot run its work: the work is dropped unrun.
    struct NoThread;

    impl BlockingWork for NoThread {
        type Error = &'static str;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            drop(work);
            Box::pin(std::future::ready(Err("no blocking thread")))
        }
    }

    /// When a [`GatedWork`] holds each piece of work.
    #[derive(Clone, Copy)]
    enum Held {
        /// Before it runs: the write has not started.
        BeforeTheWrite,
        /// After it ran, before its result is given: the write is done and
        /// the slot not yet sealed.
        AfterTheWrite,
    }

    /// A port on a thread of its own whose work waits for the test's word:
    /// each piece reports on `reached` when it gets to the gate, and goes
    /// on at one message on `open` (dropped, every piece passes).
    struct GatedWork {
        held: Held,
        reached: mpsc::UnboundedSender<()>,
        gate: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl GatedWork {
        fn new(
            held: Held,
        ) -> (
            Self,
            std::sync::mpsc::Sender<()>,
            mpsc::UnboundedReceiver<()>,
        ) {
            let (open, gate) = std::sync::mpsc::channel();
            let (reached_tx, reached) = mpsc::unbounded_channel();
            let port = Self {
                held,
                reached: reached_tx,
                gate: Arc::new(std::sync::Mutex::new(gate)),
            };
            (port, open, reached)
        }
    }

    impl BlockingWork for GatedWork {
        type Error = &'static str;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            let (held, reached, gate) = (self.held, self.reached.clone(), Arc::clone(&self.gate));
            let (done_tx, done) = oneshot::channel();
            std::thread::spawn(move || {
                let wait = || {
                    let _ = reached.send(());
                    let _ = gate.lock().unwrap().recv();
                };
                if matches!(held, Held::BeforeTheWrite) {
                    wait();
                }
                let result = work();
                if matches!(held, Held::AfterTheWrite) {
                    wait();
                }
                let _ = done_tx.send(result);
            });
            Box::pin(async move { done.await.map_err(|_| "the work was lost") })
        }
    }

    /// The work of a [`GatedWork`] port reached its gate.
    async fn at_the_gate(reached: &mut mpsc::UnboundedReceiver<()>) {
        tokio::time::timeout(GUARD, reached.recv())
            .await
            .expect("the work reaches its gate within the guard")
            .expect("the port is alive");
    }

    /// The slot `tile` gives up, as the demand caller `waiting` for it gets
    /// it: `tile` is polled so that it can, and stays pending (it claims
    /// again).
    async fn slot_given_up_by<E>(
        tile: &mut Sending<'_, E>,
        mut waiting: std::pin::Pin<Box<impl std::future::Future<Output = SlotOutcome>>>,
    ) -> crate::dds::gpu_upload::SlotClaim {
        let give_up = Instant::now() + GUARD;
        loop {
            assert!(futures::poll!(&mut *tile).is_pending());
            if let std::task::Poll::Ready(outcome) = futures::poll!(&mut waiting) {
                match outcome {
                    SlotOutcome::Claimed(slot) => return slot,
                    other => panic!("expected a slot, got {other:?}"),
                }
            }
            assert!(Instant::now() < give_up, "no slot within the guard");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// A `width` x 4 tile of one level, with no place on a unit.
    fn tile_for(width: u32) -> TileForGpu {
        TileForGpu {
            image: RgbaImage::new(width, 4),
            format: DdsFormat::BC1,
            mipmap_count: 1,
            output: file(width, 4, 1),
            reservation: None,
            in_depth: None,
        }
    }

    /// What `send_tile` answers through a port whose error is `E`.
    type Sending<'a, E> = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Result<TileEnd, DdsError>, E>> + 'a>,
    >;

    /// `tile` on its way through the channel's one operation; the future
    /// does nothing until it is polled.
    fn sending<'a, B: BlockingWork>(
        channel: &'a GpuEncoderChannel,
        tile: TileForGpu,
        cancel: &'a CancellationToken,
        port: &'a B,
    ) -> Sending<'a, B::Error> {
        Box::pin(channel.send_tile(tile, cancel, port))
    }

    /// The tile's end, within the guard.
    async fn ended<E: std::fmt::Debug>(name: &str, tile: Sending<'_, E>) -> TileEnd {
        tokio::time::timeout(GUARD, tile)
            .await
            .unwrap_or_else(|_| panic!("{name}: no end within the guard"))
            .unwrap_or_else(|e| panic!("{name}: the port failed: {e:?}"))
            .unwrap_or_else(|e| panic!("{name}: the tile failed: {e}"))
    }

    /// The tile was encoded on the GPU: its file is the size of its DDS.
    async fn gpu_encoded<E: std::fmt::Debug>(name: &str, width: u32, tile: Sending<'_, E>) {
        match ended(name, tile).await {
            TileEnd::Encoded(file) => assert_eq!(file.len(), file_len_of(width), "{name}"),
            other => panic!("{name}: expected the GPU's file, got {other:?}"),
        }
    }

    /// The tile is the CPU's, handed back with its image: the reason.
    fn handed_back_to_the_cpu(name: &str, width: u32, end: TileEnd) -> String {
        match end {
            TileEnd::Cpu {
                image,
                why: CpuWhy::HandedBack(reason),
            } => {
                assert_eq!(image.width(), width, "{name}: its own image, untouched");
                reason
            }
            other => panic!("{name}: expected the image back for the CPU, got {other:?}"),
        }
    }

    /// The whole operation for a demand tile on a free unit: a slot
    /// claimed, level 0 written by the caller, the request sent and the
    /// GPU's file returned; the tile is in the depth from its claim to its
    /// end, and gives up its place among the waiting tiles once in flight.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_is_claimed_written_sent_and_encoded_in_one_operation() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let tile = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Demand)),
            ..tile_for(12)
        };
        assert_eq!(rig.unit.load.waiting(GpuLane::Demand), 1);

        let mut tile = sending(demand, tile, &token, &Inline);
        assert!(futures::poll!(&mut tile).is_pending());
        assert_eq!(next_start(&mut finishing).await, 12, "in flight");
        assert_eq!(
            rig.targets[0].0.lock().unwrap().len(),
            12 * 4 * 4,
            "written"
        );
        assert_eq!(demand.stats().depth(), 1);
        assert_eq!(rig.unit.load.waiting(GpuLane::Demand), 0, "in flight");
        drop(open);
        gpu_encoded("tile 12", 12, tile).await;
        assert_eq!(rig.steps(), [Begin(12), Finish(12)]);
        let sample = demand.stats().take_sample().expect("the tile");
        assert_eq!(
            (
                sample.tiles(),
                sample.fallback,
                sample.cancelled,
                sample.failed
            ),
            (1, 0, 0, 0)
        );
        assert_eq!((sample.depth_max, sample.depth_now), (1, 0));
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A channel without upload slots: the worker writes level 0 itself,
    /// and the operation is the send alone.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn without_upload_slots_the_operation_sends_the_image_to_the_worker() {
        // Never the system clock: on a loaded machine the tile could wait
        // past the deadline in real time and be handed back (#539).
        let clock = FakeClock::new();
        let (unit, mut worker) = start_gpu_unit(
            SoftwareProcessor,
            UnitSpec::new(test_adapter()).with_clock(clock.shared()),
            CancellationToken::new(),
            SharedGpuHealth::new(),
        )
        .unwrap();
        let token = CancellationToken::new();
        let channel = unit.channel(GpuLane::Demand);
        gpu_encoded(
            "tile 8",
            8,
            sending(channel, tile_for(8), &token, &NoThread),
        )
        .await;
        worker.stop(GUARD).await.expect("ended").unwrap();
    }

    /// A tile moved to the CPU at the send never reaches the channel: its
    /// image back, counted `rerouted`, in no depth.
    #[test]
    fn a_tile_moved_at_the_send_is_the_cpus_and_counted_rerouted() {
        let (tx, mut rx) = mpsc::channel::<GpuEncodeRequest>(2);
        let channel = handle(tx);
        match channel.moved_at_the_send(RgbaImage::new(8, 4)) {
            TileEnd::Cpu {
                image,
                why: CpuWhy::Sooner,
            } => assert_eq!(image.width(), 8),
            other => panic!("expected the image back, got {other:?}"),
        }
        let sample = channel.stats().take_sample().expect("the tile");
        assert_eq!(
            (sample.rerouted, sample.fallback, sample.depth_max),
            (1, 0, 0)
        );
        assert!(rx.try_recv().is_err(), "nothing was sent");
    }

    /// B6: tiles waiting for a slot are the backlog. Three callers behind
    /// two held slots are three in the depth, and a job cancelled while it
    /// waits counts as cancelled. Catches: a depth that counts only the
    /// requests sent (it never passed the slot count), and cancels while
    /// waiting counted nowhere.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn tiles_waiting_for_a_slot_are_in_the_depth_and_their_cancels_counted() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let held = [claimed(demand).await, claimed(demand).await];
        let cancel = CancellationToken::new();
        let mut waiting: Vec<_> = [12, 16, 20]
            .into_iter()
            .map(|width| sending(demand, tile_for(width), &cancel, &Inline))
            .collect();
        for tile in &mut waiting {
            assert!(futures::poll!(tile).is_pending());
        }
        assert_eq!(demand.stats().depth(), 3, "the backlog");
        assert_eq!(rig.slots.waiters(GpuLane::Demand), 3);

        cancel.cancel();
        for (tile, width) in waiting.into_iter().zip([12, 16, 20]) {
            let end = ended(&format!("tile {width}"), tile).await;
            assert!(matches!(end, TileEnd::Cancelled), "{end:?}");
        }
        let sample = demand.stats().take_sample().expect("the cancels");
        assert_eq!(
            (
                sample.cancelled,
                sample.fallback,
                sample.failed,
                sample.tiles()
            ),
            (3, 0, 0, 0)
        );
        assert_eq!((sample.depth_max, sample.depth_now), (3, 0));
        assert_eq!(rig.slots.waiters(GpuLane::Demand), 0);
        drop(held);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// B6: a slot refused because the GPU failed while the tile waited is a
    /// fallback, the image back for the CPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_slot_refused_by_a_failed_gpu_is_a_fallback() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let _held = [claimed(demand).await, claimed(demand).await];
        let token = CancellationToken::new();
        let mut tile = sending(demand, tile_for(12), &token, &Inline);
        assert!(futures::poll!(&mut tile).is_pending());

        rig.health.fail("test: the device was lost");
        let reason = handed_back_to_the_cpu("tile 12", 12, ended("tile 12", tile).await);
        assert_eq!(reason, "test: the device was lost");
        let sample = demand.stats().take_sample().expect("the fallback");
        assert_eq!(
            (sample.fallback, sample.cancelled, sample.failed),
            (1, 0, 0)
        );
        assert_eq!(sample.depth_now, 0);
        rig.ends().await;
    }

    /// The cancel rule, where a fallback would be counted for an encode
    /// that never runs: a slot refused to a job already cancelled is a
    /// cancel, not a fallback, and nothing is handed back for the CPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_slot_refused_to_a_cancelled_job_is_a_cancel_and_no_fallback() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        // Failed before the tile asks: refused at once, with no wait for
        // the cancel to end.
        rig.health.fail("test: the device was lost");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let end = ended("tile 12", sending(demand, tile_for(12), &cancel, &Inline)).await;
        assert!(matches!(end, TileEnd::Cancelled), "{end:?}");
        let sample = demand.stats().take_sample().expect("the cancel");
        assert_eq!((sample.cancelled, sample.fallback), (1, 0));
        rig.ends().await;
    }

    /// B6: a slot whose level 0 cannot be written is a fallback, and fails
    /// the GPU. Catches: the failed write counted nowhere, the GPU left
    /// healthy with a slot nobody can write.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_slot_that_cannot_be_written_is_a_fallback_and_fails_the_gpu() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) =
            GatedUnit::start_with(&clock, SlottedProcessor::new().failing_writes()).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let end = ended("tile 12", sending(demand, tile_for(12), &token, &Inline)).await;
        let reason = handed_back_to_the_cpu("tile 12", 12, end);
        assert!(
            reason.starts_with("an upload slot could not be written"),
            "{reason}"
        );
        assert!(rig
            .health
            .failure()
            .is_some_and(|r| r.starts_with("an upload slot could not be written")));
        let sample = demand.stats().take_sample().expect("the fallback");
        assert_eq!(
            (sample.fallback, sample.cancelled, sample.failed),
            (1, 0, 0)
        );
        rig.ends().await;
    }

    /// The queue-age valve at the grant (#420), through the operation: a
    /// demand tile whose turn for a slot comes after it waited past the
    /// deadline is handed back for the CPU without a slot, counted as a
    /// fallback, and the slot goes to the next caller. Catches: the tile
    /// written into a slot (64 MiB) only for the worker to hand it back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_tile_that_waited_too_long_for_a_slot_is_handed_back_unwritten() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let first = claimed(demand).await;
        let _second = claimed(demand).await;
        let token = CancellationToken::new();
        let mut late = sending(demand, tile_for(12), &token, &Inline);
        assert!(futures::poll!(&mut late).is_pending());
        clock.advance(LATE);
        let mut next = Box::pin(demand.claim_slot(&token));
        assert!(futures::poll!(&mut next).is_pending());

        drop(first);
        let reason = handed_back_to_the_cpu("tile 12", 12, ended("tile 12", late).await);
        assert_eq!(
            reason,
            "waited 2001 ms for an upload slot, past the GPU's 2000 ms deadline"
        );
        let outcome = tokio::time::timeout(GUARD, next).await.expect("answered");
        assert!(
            matches!(&outcome, SlotOutcome::Claimed(slot) if slot.index() == 0),
            "the slot went to the next caller: {outcome:?}"
        );
        let sample = demand.stats().take_sample().expect("the hand-back");
        assert_eq!((sample.fallback, sample.failed, sample.tiles()), (1, 0, 0));
        assert!(rig.targets[0].0.lock().unwrap().is_empty(), "unwritten");
        assert!(rig.steps().is_empty(), "nothing reached the worker");
        assert!(!rig.health.is_failed(), "not the GPU's fault");
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A worker shut down while a tile waits for a slot fails the tile with
    /// the shutdown, as a request queued then: no CPU encode follows, and
    /// it counts as failed.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_shutdown_fails_a_tile_waiting_for_a_slot() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let _held = [claimed(demand).await, claimed(demand).await];
        let token = CancellationToken::new();
        let mut tile = sending(demand, tile_for(12), &token, &Inline);
        assert!(futures::poll!(&mut tile).is_pending());

        rig.shutdown.cancel();
        let end = tokio::time::timeout(GUARD, tile)
            .await
            .expect("answered")
            .expect("the port did not fail");
        let error = end.expect_err("failed with the shutdown").to_string();
        assert!(error.contains("GPU worker shut down"), "{error}");
        let sample = demand.stats().take_sample().expect("the failure");
        assert_eq!(
            (sample.failed, sample.fallback, sample.depth_now),
            (1, 0, 0)
        );
        rig.ends().await;
    }

    /// A port that cannot run the write gives its error back; the tile is
    /// lost with the work, counted as failed, and its slot is free again.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_write_that_cannot_be_run_is_the_ports_error() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let end = tokio::time::timeout(GUARD, sending(demand, tile_for(12), &token, &NoThread))
            .await
            .expect("answered");
        assert_eq!(end.expect_err("the port's error"), "no blocking thread");
        let sample = demand.stats().take_sample().expect("the failure");
        assert_eq!((sample.failed, sample.depth_now), (1, 0));
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // ---- H: the caller's hand-off (#475) ---------------------------------

    /// The rule, given values: a demand tile, with a slot it did not wait
    /// for, taken by a worker it woke. Catches: prefetch tiles, tiles that
    /// waited in the slot queue or behind a tile in flight, and tiles
    /// without a slot sampled.
    #[test]
    fn only_a_plain_demand_tile_taken_by_an_idle_worker_samples_the_hand_off() {
        use super::inner::samples_handoff;
        use GpuLane::{Demand, Prefetch};
        for (lane, slot_waited, while_idle, samples) in [
            (Demand, Some(false), true, true),
            (Demand, Some(true), true, false),
            (Demand, None, true, false),
            (Demand, Some(false), false, false),
            (Prefetch, Some(false), true, false),
            (Prefetch, Some(true), false, false),
        ] {
            assert_eq!(
                samples_handoff(lane, slot_waited, while_idle),
                samples,
                "{lane:?}, slot waited {slot_waited:?}, idle {while_idle}"
            );
        }
    }

    /// A plain demand tile records its hand-off: the time from its slot
    /// granted to the worker taking its request, here its 5 ms write.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_plain_demand_tile_records_its_hand_off() {
        let clock = FakeClock::new();
        let (rig, open, _finishing) = GatedUnit::start(&clock).await;
        drop(open);
        let token = CancellationToken::new();
        let port = Taking(clock.clone(), Duration::from_millis(5));
        assert_eq!(rig.unit.load.handoff.get(), None);
        let demand = rig.unit.channel(GpuLane::Demand);
        gpu_encoded("tile 12", 12, sending(demand, tile_for(12), &token, &port)).await;
        assert_eq!(
            rig.unit.load.handoff.get(),
            Some(Duration::from_millis(5)),
            "from the grant to the worker taking it"
        );
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A prefetch tile gives no hand-off sample, however plain: a hold or a
    /// yield would put the length of a demand burst into `H`.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_prefetch_tile_records_no_hand_off() {
        let clock = FakeClock::new();
        let (rig, open, _finishing) = GatedUnit::start(&clock).await;
        drop(open);
        let token = CancellationToken::new();
        let port = Taking(clock.clone(), Duration::from_millis(5));
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        gpu_encoded(
            "tile 12",
            12,
            sending(prefetch, tile_for(12), &token, &port),
        )
        .await;
        assert_eq!(rig.unit.load.handoff.get(), None);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A demand tile that waited for its slot gives no sample: its wait
    /// for the slot is not its hand-off.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_tile_that_waited_for_its_slot_records_no_hand_off() {
        let clock = FakeClock::new();
        let (rig, open, _finishing) = GatedUnit::start(&clock).await;
        drop(open);
        let demand = rig.unit.channel(GpuLane::Demand);
        let first = claimed(demand).await;
        let _second = claimed(demand).await;
        let token = CancellationToken::new();
        let port = Taking(clock.clone(), Duration::from_millis(5));
        let mut tile = sending(demand, tile_for(12), &token, &port);
        assert!(futures::poll!(&mut tile).is_pending());
        clock.advance(Duration::from_millis(100));
        drop(first);
        gpu_encoded("tile 12", 12, tile).await;
        assert_eq!(rig.unit.load.handoff.get(), None);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A demand tile whose request waited in the channel behind a tile in
    /// flight gives no sample either: that wait is the tile ahead's, which
    /// the estimate counts as `P`.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_demand_tile_queued_behind_a_tile_in_flight_records_no_hand_off() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let (five, seven) = (
            Taking(clock.clone(), Duration::from_millis(5)),
            Taking(clock.clone(), Duration::from_millis(7)),
        );
        let mut first = sending(demand, tile_for(12), &token, &five);
        assert!(futures::poll!(&mut first).is_pending());
        assert_eq!(next_start(&mut finishing).await, 12, "in flight");
        let mut second = sending(demand, tile_for(16), &token, &seven);
        assert!(futures::poll!(&mut second).is_pending());
        drop(open);
        gpu_encoded("tile 12", 12, first).await;
        gpu_encoded("tile 16", 16, second).await;
        assert_eq!(
            rig.unit.load.handoff.get(),
            Some(Duration::from_millis(5)),
            "the first tile's alone"
        );
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // ---- The yield, inside the operation ---------------------------------

    /// The operation claims again for a tile that yielded: a prefetch tile
    /// written ahead whose slot a demand caller takes comes back from the
    /// worker, waits in the depth until the unit has no demand tile, claims,
    /// writes and sends again, and is encoded on the GPU once. It keeps its
    /// place among the unit's waiting tiles throughout and gives no
    /// hand-off sample. Catches: the loop left to the caller, a yielded
    /// tile out of the depth while it waits, its reservation dropped or
    /// doubled, the tile sent to the CPU.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_yielded_tile_claims_again_inside_the_operation() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let port = Taking(clock.clone(), Duration::from_millis(5));

        let mut tile4 = sending(prefetch, tile_for(4), &token, &port);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let ahead = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Prefetch)),
            ..tile_for(8)
        };
        let mut tile8 = sending(prefetch, ahead, &token, &port);
        assert!(futures::poll!(&mut tile8).is_pending());
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "prefetch sent"]);
        assert_eq!(prefetch.stats().depth(), 2);

        let loan = demand_slot_at_once(demand);
        open.send(()).unwrap(); // tile 4 finishes, the void request is answered
        gpu_encoded("tile 4", 4, tile4).await;
        waits_for("tile 8 waits to claim again", || {
            let _ = futures::FutureExt::now_or_never(&mut tile8);
            rig.slots.waiters(GpuLane::Prefetch) == 1
        })
        .await;
        assert_eq!(prefetch.stats().depth(), 1, "in the depth while it waits");
        assert_eq!(
            rig.unit.load.waiting(GpuLane::Prefetch),
            1,
            "it keeps its place"
        );
        assert_eq!(begins(&rig.steps(), 8), 0);

        drop(loan); // the demand tile never comes
        assert!(futures::poll!(&mut tile8).is_pending());
        assert_eq!(next_start(&mut finishing).await, 8, "in flight, at last");
        assert_eq!(rig.unit.load.waiting(GpuLane::Prefetch), 0);
        drop(open);
        gpu_encoded("tile 8", 8, tile8).await;
        assert_eq!(begins(&rig.steps(), 8), 1);
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!(
            (
                sample.tiles(),
                sample.yielded,
                sample.fallback,
                sample.cancelled
            ),
            (2, 1, 0, 0)
        );
        assert_eq!(sample.depth_now, 0);
        assert_eq!(rig.unit.load.handoff.get(), None, "prefetch gives no H");
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A prefetch claim wanted back before its write has started gives the
    /// slot up at once: nothing is written, the waiting demand caller gets
    /// the slot, and the tile claims again. Catches: 64 MiB written into a
    /// slot only to be given up at its seal, with the demand caller waiting
    /// for that write.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_prefetch_claim_recalled_before_its_write_writes_nothing() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::BeforeTheWrite);

        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &token, &port);
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "prefetch"]);

        let cancel = CancellationToken::new();
        let mut waiting = Box::pin(demand.claim_slot(&cancel));
        assert!(futures::poll!(&mut waiting).is_pending());
        write.send(()).unwrap(); // the write may start: it does not
        let slot = slot_given_up_by(&mut tile8, waiting).await;
        assert_eq!(slot.index(), 1);
        assert!(
            rig.targets[1].0.lock().unwrap().is_empty(),
            "nothing was written for the recalled claim"
        );
        assert_eq!(prefetch.stats().depth(), 2, "tile 8 waits to claim again");
        assert_eq!(prefetch.queued(), 0, "nothing was sent");

        drop(slot);
        drop(write);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        gpu_encoded("tile 8", 8, tile8).await;
        assert_eq!(begins(&rig.steps(), 8), 1);
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.yielded, sample.fallback), (2, 1, 0));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A tile can yield more than once: recalled at its seal twice, by two
    /// demand callers that each arrived during its write, it is written a
    /// third time and encoded once, counted `yielded` twice.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_that_yields_twice_is_encoded_once() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::AfterTheWrite);

        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &token, &port);
        for round in 1..=2 {
            // Written, not yet sealed; a demand caller arrives and waits.
            assert!(futures::poll!(&mut tile8).is_pending());
            at_the_gate(&mut reached).await;
            let cancel = CancellationToken::new();
            let mut waiting = Box::pin(demand.claim_slot(&cancel));
            assert!(futures::poll!(&mut waiting).is_pending(), "round {round}");
            write.send(()).unwrap();
            // The seal is refused: the demand caller gets the slot.
            let slot = slot_given_up_by(&mut tile8, waiting).await;
            assert_eq!(prefetch.queued(), 0, "round {round}: nothing was sent");
            // The demand tile never comes: tile 8 claims again.
            drop(slot);
        }
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        drop(write);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        gpu_encoded("tile 8", 8, tile8).await;
        assert_eq!(begins(&rig.steps(), 8), 1);
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.yielded, sample.fallback), (2, 2, 0));
        assert_eq!(sample.depth_now, 0);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A job cancelled during the write of a tile that has already yielded
    /// once: nothing is sent, the tile ends cancelled and is counted so
    /// (and `yielded` once), and its slot is free.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_cancel_during_the_second_write_ends_the_tile() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let cancel = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::AfterTheWrite);

        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &cancel, &port);
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        let mut waiting = Box::pin(demand.claim_slot(&token));
        assert!(futures::poll!(&mut waiting).is_pending());
        write.send(()).unwrap();
        let slot = slot_given_up_by(&mut tile8, waiting).await;
        drop(slot);
        // The second write: done, and the job is cancelled before the seal.
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        cancel.cancel();
        write.send(()).unwrap();
        let end = ended("tile 8", tile8).await;
        assert!(matches!(end, TileEnd::Cancelled), "{end:?}");
        assert_eq!(prefetch.queued(), 0, "nothing was sent");
        assert_eq!(rig.slots.states(), vec!["prefetch begun", "free"]);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        assert_eq!(begins(&rig.steps(), 8), 0);
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!(
            (
                sample.tiles(),
                sample.yielded,
                sample.cancelled,
                sample.fallback
            ),
            (1, 1, 1, 0)
        );
        assert_eq!(sample.depth_now, 0);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A yielded tile cancelled while it waits to claim again counts as
    /// cancelled too: `yielded` says what happened to it on the way, and
    /// `cancelled` how it ended.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_yielded_tile_cancelled_while_it_waits_again_counts_as_cancelled() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let cancel = CancellationToken::new();

        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &cancel, &Inline);
        assert!(futures::poll!(&mut tile8).is_pending());
        let loan = demand_slot_at_once(demand);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        waits_for("tile 8 waits to claim again", || {
            let _ = futures::FutureExt::now_or_never(&mut tile8);
            rig.slots.waiters(GpuLane::Prefetch) == 1
        })
        .await;

        cancel.cancel();
        let end = ended("tile 8", tile8).await;
        assert!(matches!(end, TileEnd::Cancelled), "{end:?}");
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!(
            (
                sample.tiles(),
                sample.yielded,
                sample.cancelled,
                sample.depth_now
            ),
            (1, 1, 1, 0)
        );
        drop(loan);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// The request made void between the worker's look and its secure: the
    /// worker, woken by a prefetch request with no demand tile coming,
    /// takes it to begin it; before it secures the slot, demand callers
    /// take every slot, the request's included. The tile is not begun: it
    /// yields. Catches: a slot taken over by the worker after it went to a
    /// demand caller.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_request_made_void_after_the_worker_took_it_yields() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let rig = Arc::new(rig);
        let prefetch = rig.unit.channel(GpuLane::Prefetch);
        let slot = claimed(prefetch).await;
        // The worker reads its clock when it has taken a request and
        // before it admits it: there, two demand callers claim, the first
        // the free slot, the second the request's.
        let (took_tx, took) = std::sync::mpsc::channel();
        let hooked = Arc::clone(&rig);
        clock.at_the_workers_clock_read(move || {
            if hooked.unit.channel(GpuLane::Prefetch).queued() != 0 {
                return false; // not taken yet
            }
            let claims = [
                slot_now(&hooked.slots, GpuLane::Demand),
                slot_now(&hooked.slots, GpuLane::Demand),
            ];
            let _ = took_tx.send(claims);
            true
        });

        // Not `lent`: the worker answers this yield on its own thread, with
        // no finish to hold it, so the answer may come before a first
        // poll's look at the reply.
        let tile8 = submit_lending(prefetch, 8, slot, CancellationToken::new());
        let yielded = yielded_within_the_guard("tile 8", tile8).await;
        assert_eq!(yielded.image.width(), 8);
        let claims = took
            .recv_timeout(GUARD)
            .expect("the demand callers claimed");
        assert_eq!(rig.slots.states(), vec!["demand", "demand"]);
        assert!(rig.steps().is_empty(), "tile 8 was not begun");
        claims[0]
            .write(&RgbaImage::new(4, 4))
            .expect("the demand caller's slot is its own");
        drop(claims);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        let rig = Arc::try_unwrap(rig)
            .unwrap_or_else(|_| panic!("the clock's hook is gone once it has run"));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // ---- The paced demand run --------------------------------------------

    /// A paced run of demand tiles, one at a time, with a prefetch stream
    /// waiting: while the unit has a demand tile, coming or in flight,
    /// prefetch claims nothing, so each demand tile after the first finds
    /// the free slot free, and the only yield of the run is the tile that
    /// was written ahead when it began. The prefetch tiles' writes are held
    /// at a gate: one begun in a gap would keep its slot for the whole run.
    /// Catches: prefetch given the free slot in each gap, where it is
    /// written, recalled by the next demand tile (which waits for that
    /// write) and written again, once a demand tile.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_paced_demand_run_keeps_the_free_slot_and_prefetch_yields_once() {
        const DEMAND: [u32; 4] = [100, 104, 108, 112];
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::BeforeTheWrite);

        // A prefetch stream: tile 4 in flight, tile 8 written ahead, tile
        // 12 waiting its turn.
        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let mut tile8 = sending(prefetch, tile_for(8), &token, &port);
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        write.send(()).unwrap();
        waits_for("tile 8 is written ahead and sent", || {
            let _ = futures::FutureExt::now_or_never(&mut tile8);
            rig.slots.states() == ["prefetch begun", "prefetch sent"]
        })
        .await;
        let mut tile12 = sending(prefetch, tile_for(12), &token, &port);
        assert!(futures::poll!(&mut tile12).is_pending());

        // The run: each demand tile arrives while the one before is in
        // flight, and must have its slot on its first poll.
        let mut tiles = Vec::new();
        for (k, width) in DEMAND.into_iter().enumerate() {
            let slot = demand_slot_at_once(demand);
            tiles.push(sent_with(demand, width, slot, CancellationToken::new()));
            // The tile ahead finishes (tile 4 first), and this one is
            // begun: in flight, with the other slot free.
            open.send(()).unwrap();
            assert_eq!(next_start(&mut finishing).await, width);
            for tile in [&mut tile8, &mut tile12] {
                assert!(futures::poll!(tile).is_pending());
            }
            let free = rig.slots.states().iter().filter(|s| **s == "free").count();
            assert_eq!(free, 1, "tile {k}: the other slot is free, and stays so");
            assert!(
                reached.try_recv().is_err(),
                "tile {k}: no prefetch write was started in the gap"
            );
        }
        // The last demand tile finishes: the unit has none, and prefetch
        // goes on.
        drop(write);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        for (tile, width) in tiles.into_iter().zip(DEMAND) {
            encoded_within_the_guard(&format!("tile {width}"), tile).await;
        }
        // Together: each claims in its turn, and neither may wait unpolled
        // on a slot it was granted.
        futures::join!(
            gpu_encoded("tile 8", 8, tile8),
            gpu_encoded("tile 12", 12, tile12)
        );
        let steps = rig.steps();
        assert_eq!((begins(&steps, 8), begins(&steps, 12)), (1, 1), "{steps:?}");
        let sample = prefetch.stats().take_sample().expect("the tiles");
        assert_eq!(
            (sample.tiles(), sample.yielded, sample.fallback),
            (3, 1, 0),
            "one yield for the run: the tile written ahead when it began"
        );
        let sample = demand.stats().take_sample().expect("the tiles");
        assert_eq!((sample.tiles(), sample.fallback), (4, 0));
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // ---- The operation's future dropped ----------------------------------

    /// A tile whose encode is dropped while it waits for a slot leaves the
    /// queue, the depth and its place on the unit.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_dropped_while_it_waits_for_a_slot_leaves_nothing() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let held = [claimed(demand).await, claimed(demand).await];
        let token = CancellationToken::new();
        let tile = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Demand)),
            ..tile_for(12)
        };
        let mut tile = sending(demand, tile, &token, &Inline);
        assert!(futures::poll!(&mut tile).is_pending());
        assert_eq!(demand.stats().depth(), 1);

        drop(tile);
        assert_eq!(demand.stats().depth(), 0);
        assert_eq!(rig.slots.waiters(GpuLane::Demand), 0);
        assert_eq!(rig.unit.load.waiting(GpuLane::Demand), 0);
        drop(held);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A tile whose encode is dropped during its write: the write ends on
    /// its thread, and the slot is free again with it; nothing is sent.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_dropped_during_its_write_frees_its_slot() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::AfterTheWrite);
        let tile = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Demand)),
            ..tile_for(12)
        };
        let mut tile = sending(demand, tile, &token, &port);
        assert!(futures::poll!(&mut tile).is_pending());
        at_the_gate(&mut reached).await;
        assert_eq!(rig.slots.states(), vec!["demand", "free"]);

        drop(tile);
        assert_eq!(demand.stats().depth(), 0);
        drop(write);
        waits_for("the write's thread gives the slot back", || {
            rig.slots.states() == ["free", "free"]
        })
        .await;
        assert_eq!(rig.unit.load.waiting(GpuLane::Demand), 0);
        assert_eq!(demand.queued(), 0);
        assert!(rig.steps().is_empty());
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A prefetch tile whose encode is dropped while its request is queued
    /// and held leaves as a cancelled one does: its slot is free at once,
    /// and the worker takes the request out of the channel and drops it,
    /// with its place on the unit. Catches: the slot, the image and the
    /// place kept in the channel until the demand tiles pause.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_held_tile_dropped_while_queued_leaves_as_a_cancelled_one_does() {
        let clock = FakeClock::new();
        let (rig, _open, _finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let (port, write, mut reached) = GatedWork::new(Held::AfterTheWrite);
        let tile = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Prefetch)),
            ..tile_for(8)
        };
        // Written with no demand tile about; a demand caller then claims
        // the other slot, so the request is sent to a worker that holds it.
        let mut tile8 = sending(prefetch, tile, &token, &port);
        assert!(futures::poll!(&mut tile8).is_pending());
        at_the_gate(&mut reached).await;
        let idles = rig.idles();
        let coming = claimed(demand).await;
        waits_for("the worker sees the demand tile coming", || {
            rig.idles() > idles
        })
        .await;
        write.send(()).unwrap();
        waits_for("tile 8 is sent, and held", || {
            let _ = futures::FutureExt::now_or_never(&mut tile8);
            prefetch.queued() == 1
        })
        .await;
        assert_eq!(rig.slots.states(), vec!["prefetch sent", "demand"]);

        drop(tile8);
        assert_eq!(
            rig.slots.states(),
            vec!["free", "demand"],
            "its slot is free as it is dropped, during the hold"
        );
        assert_eq!(prefetch.stats().depth(), 0);
        // The channel frees its capacity as the worker receives the request,
        // and the worker drops the request's place on the unit only after
        // that, on its own thread: wait for both, never read the second
        // the moment the first is seen.
        waits_for(
            "the worker took the request out of the channel and dropped its place",
            || prefetch.queued() == 0 && rig.unit.load.waiting(GpuLane::Prefetch) == 0,
        )
        .await;
        assert!(rig.steps().is_empty(), "never begun");
        drop(coming);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A tile whose encode is dropped once the worker has begun it is
    /// finished all the same, answering nobody, and its slot comes back.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_tile_dropped_once_begun_is_finished_and_its_slot_comes_back() {
        use Step::{Begin, Finish};
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let demand = rig.unit.channel(GpuLane::Demand);
        let token = CancellationToken::new();
        let mut tile = sending(demand, tile_for(12), &token, &Inline);
        assert!(futures::poll!(&mut tile).is_pending());
        assert_eq!(next_start(&mut finishing).await, 12, "in flight");

        drop(tile);
        assert_eq!(demand.stats().depth(), 0);
        assert_eq!(rig.slots.states(), vec!["demand begun", "free"]);
        drop(open);
        waits_for("the tile is finished", || {
            rig.steps() == [Begin(12), Finish(12)]
        })
        .await;
        waits_for("its slot is free", || {
            rig.slots.states() == ["free", "free"]
        })
        .await;
        rig.shutdown.cancel();
        rig.ends().await;
    }

    /// A yielded tile whose encode is dropped while it waits to claim
    /// again leaves the queue, the depth and its place.
    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn a_yielded_tile_dropped_while_it_waits_again_leaves_nothing() {
        let clock = FakeClock::new();
        let (rig, open, mut finishing) = GatedUnit::start(&clock).await;
        let (demand, prefetch) = (
            rig.unit.channel(GpuLane::Demand),
            rig.unit.channel(GpuLane::Prefetch),
        );
        let token = CancellationToken::new();
        let mut tile4 = sending(prefetch, tile_for(4), &token, &Inline);
        assert!(futures::poll!(&mut tile4).is_pending());
        assert_eq!(next_start(&mut finishing).await, 4, "tile 4 in flight");
        let ahead = TileForGpu {
            reservation: Some(rig.unit.load.reserve(GpuLane::Prefetch)),
            ..tile_for(8)
        };
        let mut tile8 = sending(prefetch, ahead, &token, &Inline);
        assert!(futures::poll!(&mut tile8).is_pending());
        let loan = demand_slot_at_once(demand);
        drop(open);
        gpu_encoded("tile 4", 4, tile4).await;
        waits_for("tile 8 waits to claim again", || {
            let _ = futures::FutureExt::now_or_never(&mut tile8);
            rig.slots.waiters(GpuLane::Prefetch) == 1
        })
        .await;

        drop(tile8);
        assert_eq!(rig.slots.waiters(GpuLane::Prefetch), 0);
        assert_eq!(prefetch.stats().depth(), 0);
        assert_eq!(rig.unit.load.waiting(GpuLane::Prefetch), 0);
        drop(loan);
        assert_eq!(rig.slots.states(), vec!["free", "free"]);
        rig.shutdown.cancel();
        rig.ends().await;
    }

    // =========================================================================
    // The loop's and the channel's decisions, each given its state
    // =========================================================================
    //
    // The worker loop is synchronous: with every sender dropped before the
    // call, `next_take` answers `End` once the queues are empty and an idle
    // wait returns at once with both lanes closed, so the loop runs to its
    // end on the test's own thread ([`drive`]). What a gate did on a worker
    // thread is done inside the processor's callbacks: advance the clock,
    // cancel the shutdown, fail the health, panic. The channel's side is
    // driven by polling its futures against a raw receiver: the test plays
    // the worker.

    /// A unit's channels hold one request per upload slot, and a processor
    /// without slots keeps the channel's own capacity. Catches: a capacity
    /// set by a policy again.
    #[test]
    fn a_units_channels_hold_one_request_per_slot_or_the_default() {
        assert_eq!(channel_capacity(Some(2)), 2);
        assert_eq!(channel_capacity(Some(1)), 1);
        assert_eq!(channel_capacity(None), CHANNEL_CAPACITY);
    }

    /// With both lanes closed an idle worker's wait returns at once: the
    /// loop then sees every sender gone. Catches: a wait on two closed
    /// channels, which only a shutdown or a failure would end.
    #[test]
    fn with_both_lanes_closed_the_wake_is_at_once() {
        let (demand, prefetch, mut queues) = lanes();
        drop((demand, prefetch));
        let woken = futures::FutureExt::now_or_never(next_wake(
            &mut queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &mut None,
            LaneState::default(),
        ));
        assert!(matches!(woken, Some(Woken::Signal)));
    }

    /// What a finished tile gives the unit's load: its time and `L` only
    /// when it succeeded, `L` only when it was begun with nothing in
    /// flight, and `P` only when the worker had more work at the previous
    /// finish. Catches: a period from an idle gap, a latency from a tile
    /// that shared the GPU, a figure from a failed tile.
    #[test]
    fn a_finish_samples_latency_alone_and_period_only_after_a_backlog() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(30);
        let ms30 = Some(Duration::from_millis(30));
        for (ok, overlapped, backlogged, previous, samples) in [
            (true, false, true, Some(t0), (true, true, ms30)),
            (true, false, false, Some(t0), (true, true, None)),
            (true, true, false, Some(t0), (true, false, None)),
            (true, true, true, Some(t0), (true, false, ms30)),
            (true, false, true, None, (true, true, None)),
            (false, false, true, Some(t0), (false, false, None)),
        ] {
            let s = finish_samples(ok, overlapped, backlogged, previous, t1);
            assert_eq!(
                (s.tile, s.latency, s.period),
                samples,
                "ok {ok}, overlapped {overlapped}, backlogged {backlogged}, previous {previous:?}"
            );
        }
        assert_eq!(
            finish_samples(false, true, true, Some(t0), t1),
            FinishSamples::NONE
        );
    }

    /// After a finish the worker is backlogged when the tile succeeded and
    /// work is left: a tile begun, or a request in either lane. Catches: an
    /// idle worker's next finish taken as a period, or a failed tile's.
    #[test]
    fn a_worker_is_backlogged_after_a_good_finish_with_work_left() {
        use QueueState::{Closed, Empty, Ready};
        for (ok, begun, demand, prefetch, backlogged) in [
            (true, 0, Empty, Empty, false),
            (true, 0, Closed, Closed, false),
            (true, 1, Empty, Empty, true),
            (true, 0, Ready, Empty, true),
            (true, 0, Empty, Ready, true),
            (false, 1, Ready, Ready, false),
        ] {
            assert_eq!(
                still_backlogged(ok, begun, demand, prefetch),
                backlogged,
                "ok {ok}, begun {begun}, {demand:?}, {prefetch:?}"
            );
        }
    }

    /// On a miss the worker hands back what waited behind the tile before
    /// it answers the tile, so it is never a request its caller sent after
    /// the reply; a late tile hands back the lanes with a deadline only;
    /// three misses fail the GPU, hand back everything, answer and end the
    /// loop. Catches: the answer moved ahead of a hand-back, prefetch
    /// handed back for a late tile.
    #[test]
    fn a_late_tile_hands_the_queue_back_before_it_is_answered() {
        use super::inner::{BegunLanes, FinishStep::*};
        assert_eq!(
            finish_steps(&Verdict::Missed { late: true }),
            [
                AbandonBegun(BegunLanes::WithDeadline),
                HandBackQueued(GpuLane::Demand),
                Answer
            ]
        );
        assert_eq!(finish_steps(&Verdict::Missed { late: false }), [Answer]);
        assert_eq!(finish_steps(&Verdict::InTime), [Answer]);
        for hung in [false, true] {
            let failed = Verdict::Failed {
                reason: "three misses".to_string(),
                hung,
            };
            assert_eq!(
                finish_steps(&failed),
                [
                    FailHealth,
                    AbandonBegun(BegunLanes::All),
                    HandBackAll,
                    Answer,
                    End(LoopEnd::Missed { hung })
                ]
            );
        }
    }

    /// A healthy GPU whose load reads `clock`.
    fn watched_gpu(clock: &FakeClock) -> crate::dds::compute::ScheduledGpu {
        let reading = clock.clone();
        crate::dds::compute::ScheduledGpu {
            health: SharedGpuHealth::new(),
            load: Arc::new(GpuUnitLoad::with_clock(move || reading.now())),
        }
    }

    /// A GPU whose oldest tile in flight has run past the stuck limit is
    /// failed as stuck, and the watch ends. Catches: a watch that never
    /// fails a GPU no tile reaches any more.
    #[test]
    fn a_stuck_gpu_ends_its_watch() {
        use crate::dds::compute::STUCK_AFTER;
        let clock = FakeClock::new();
        let gpu = watched_gpu(&clock);
        gpu.load.set_in_flight(1, clock.now());
        clock.advance(STUCK_AFTER);
        assert_eq!(watch_tick(&gpu), WatchTick::Stop);
        assert!(gpu.health.is_stuck());
    }

    /// While tiles are in flight, and not stuck, each tick wakes the
    /// callers waiting on the unit, so a demand tile behind a late one
    /// looks again. Catches: callers left asleep behind a late tile.
    #[test]
    fn tiles_in_flight_wake_the_callers() {
        let clock = FakeClock::new();
        let gpu = watched_gpu(&clock);
        gpu.load.set_in_flight(1, clock.now());
        clock.advance(TILE_DEADLINE);
        let mut woken = std::pin::pin!(gpu.load.watched());
        woken.as_mut().enable();
        assert_eq!(watch_tick(&gpu), WatchTick::WakeCallers);
        assert!(futures::FutureExt::now_or_never(woken).is_some());
        assert!(!gpu.health.is_failed());
    }

    /// An idle unit's tick wakes nobody and fails nothing.
    #[test]
    fn an_idle_unit_wakes_nobody() {
        let clock = FakeClock::new();
        let gpu = watched_gpu(&clock);
        let mut woken = std::pin::pin!(gpu.load.watched());
        woken.as_mut().enable();
        assert_eq!(watch_tick(&gpu), WatchTick::Idle);
        assert!(futures::FutureExt::now_or_never(woken).is_none());
        assert!(!gpu.health.is_failed());
    }

    // -------------------------------------------------------------------------
    // The loop's reactions, the loop on the test's thread
    // -------------------------------------------------------------------------

    /// An idle unit's load, on no clock the loop reads.
    fn idle_load() -> Arc<GpuUnitLoad> {
        Arc::new(GpuUnitLoad::new())
    }

    /// The worker loop around `processor` on the test's own thread, to its
    /// end, publishing to `load`, with the production rule. Every sender of
    /// `queues` must be gone already: with both lanes closed the loop never
    /// waits ([`with_both_lanes_closed_the_wake_is_at_once`]), so it ends
    /// once its queue is served, or sooner. What happens during a tile is
    /// done by the processor's own callbacks.
    fn drive<P: PipelinedProcessor>(
        processor: P,
        queues: impl Into<WorkerQueues>,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        clock: &FakeClock,
        load: &Arc<GpuUnitLoad>,
    ) -> LoopEnd {
        let queues = queues.into();
        assert!(
            queues.demand.is_closed() && queues.prefetch.is_closed(),
            "every sender is dropped before the drive, so the loop can end"
        );
        drive_while_the_processor_sends(processor, queues, shutdown, health, clock, load)
    }

    /// [`drive`], where the processor holds the last sender of a lane: it
    /// sends a request during a tile and then drops the sender, before the
    /// loop can next look for work.
    fn drive_while_the_processor_sends<P: PipelinedProcessor>(
        processor: P,
        queues: WorkerQueues,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        clock: &FakeClock,
        load: &Arc<GpuUnitLoad>,
    ) -> LoopEnd {
        super::inner::run_worker_loop(
            processor,
            queues,
            shutdown.clone(),
            health.clone(),
            RULE,
            clock.shared(),
            UnitWorker {
                load: Arc::clone(load),
                device: "GPU".to_string(),
                trial: None,
            },
        )
    }

    /// The reply the loop left for a request; panics when it left none.
    fn answer(mut reply: oneshot::Receiver<GpuEncodeReply>) -> GpuEncodeReply {
        reply.try_recv().expect("the loop answered the request")
    }

    /// A request of `width` sent on `tx` holding a place in `load`'s
    /// waiting tiles of `lane`.
    fn sent_reserved(
        tx: &mpsc::Sender<GpuEncodeRequest>,
        clock: &FakeClock,
        width: u32,
        load: &Arc<GpuUnitLoad>,
        lane: GpuLane,
    ) -> oneshot::Receiver<GpuEncodeReply> {
        let (request, reply) = request(clock, width);
        tx.try_send(request.with_reservation(load.reserve(lane)))
            .expect("channel has room");
        reply
    }

    /// What ends an idle loop, in its order: a GPU found stuck, then the
    /// shutdown, then a failure from outside (the device lost), then both
    /// lanes closed and served. How each answers the queue of both lanes,
    /// and whether the processor is dropped ([`ending_of`]): only a stuck
    /// GPU's is left undropped. Catches: a shutdown that hands the queue
    /// back, a failure that ends the loop as a shutdown, a stuck GPU's
    /// device dropped, a queue left unanswered.
    #[test]
    fn the_loop_ends_by_stuck_then_shutdown_then_failure_then_closed() {
        for (stuck, shut_down, failed, end) in [
            (false, false, false, LoopEnd::Closed),
            (false, false, true, LoopEnd::DeviceLost),
            (false, true, false, LoopEnd::ShutDown),
            (false, true, true, LoopEnd::ShutDown),
            (true, false, false, LoopEnd::Stuck),
            (true, true, true, LoopEnd::Stuck),
        ] {
            let case = format!("stuck {stuck}, shut down {shut_down}, failed {failed}");
            let clock = FakeClock::new();
            let (demand_tx, prefetch_tx, queues) = lanes();
            let demand = one(&demand_tx, &clock, 4);
            let prefetch = one(&prefetch_tx, &clock, 8);
            drop((demand_tx, prefetch_tx));
            let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
            if failed {
                health.fail("lost");
            }
            if shut_down {
                shutdown.cancel();
            }
            if stuck {
                health.fail_stuck("GPU stuck: test");
            }
            let (processor, probe) = released(SoftwareProcessor);

            let ended = drive(processor, queues, &shutdown, &health, &clock, &idle_load());

            assert_eq!(ended, end, "{case}");
            for (reply, width) in [(answer(demand), 4), (answer(prefetch), 8)] {
                match end {
                    LoopEnd::Closed => assert_eq!(
                        processed(reply).0.unwrap().len(),
                        file_len_of(width),
                        "{case}"
                    ),
                    LoopEnd::ShutDown => assert_eq!(
                        error_text(&processed(reply).0),
                        "Compression failed: GPU worker shut down",
                        "{case}"
                    ),
                    _ => {
                        let (image, reason) = returned(reply);
                        assert_eq!(image.width(), width, "{case}");
                        assert_eq!(Some(reason.as_str()), health.failure(), "{case}");
                    }
                }
            }
            assert_eq!(probe.dropped(), end != LoopEnd::Stuck, "{case}");
        }
    }

    /// A shutdown during a tile begins nothing more: the tiles begun are
    /// finished and answered, and the queue fails with the shutdown.
    /// Catches: a begun tile dropped or handed back at a shutdown, a tile
    /// begun after it, the queue handed back instead of failed.
    #[test]
    fn a_shutdown_finishes_the_tiles_begun_and_fails_the_queue() {
        // Depth one: the shutdown comes during tile 4.
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        drop(tx);
        let shutdown = CancellationToken::new();
        let started = Started::default();
        let processor = FnProcessor({
            let (seen, stop) = (Arc::clone(&started), shutdown.clone());
            move |image: RgbaImage, _: &mut GpuTileTiming| {
                seen.lock().unwrap().push(image.width());
                stop.cancel();
                Ok(())
            }
        });
        let ended = drive(
            processor,
            rx,
            &shutdown,
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::ShutDown);
        assert_eq!(*started.lock().unwrap(), [4]);
        let mut replies = replies.into_iter().map(answer);
        let first = processed(replies.next().unwrap()).0.unwrap();
        assert_eq!(first.len(), file_len_of(4));
        for reply in replies {
            assert_eq!(
                error_text(&processed(reply).0),
                "Compression failed: GPU worker shut down"
            );
        }

        // Depth two: during tile 8's begin, tile 4 begun ahead of it.
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        drop(tx);
        let shutdown = CancellationToken::new();
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_begin({
            let stop = shutdown.clone();
            move |width| {
                if width == 8 {
                    stop.cancel();
                }
                Ok(())
            }
        });
        let ended = drive(
            processor,
            rx,
            &shutdown,
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::ShutDown);
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Finish(8)]);
        let mut replies = replies.into_iter().map(answer);
        encoded(replies.next().unwrap());
        encoded(replies.next().unwrap());
        assert_eq!(
            error_text(&processed(replies.next().unwrap()).0),
            "Compression failed: GPU worker shut down"
        );
    }

    /// A panic in a tile's begin or finish fails that tile with the panic's
    /// message and fails the GPU; every other tile begun and every request
    /// queued in either lane comes back with its image, nothing is left in
    /// flight or waiting, and the processor is left undropped. Catches: the
    /// queue failed instead of handed back, a lane forgotten, a place or a
    /// tile in flight left counted, a panicked device dropped.
    #[test]
    fn a_panic_fails_its_tile_and_hands_back_every_begun_and_queued_tile() {
        use Phase::{Begin, Finish};
        for in_begin in [false, true] {
            let clock = FakeClock::new();
            let load = idle_load();
            let (demand_tx, prefetch_tx, queues) = lanes();
            let r4 = sent_reserved(&demand_tx, &clock, 4, &load, GpuLane::Demand);
            let r8 = sent_reserved(&demand_tx, &clock, 8, &load, GpuLane::Demand);
            let r12 = sent_reserved(&prefetch_tx, &clock, 12, &load, GpuLane::Prefetch);
            let r16 = sent_reserved(&prefetch_tx, &clock, 16, &load, GpuLane::Prefetch);
            drop((demand_tx, prefetch_tx));
            let (processor, seen) = TwoPhase::new();
            let (panics_on, processor) = if in_begin {
                let processor = processor.on_begin(|width| {
                    assert_ne!(width, 8, "kernel asserted on width 8");
                    Ok(())
                });
                (8, processor)
            } else {
                let processor = processor.on_finish(|width| {
                    assert_ne!(width, 4, "kernel asserted on width 4");
                    Ok(())
                });
                (4, processor)
            };
            let dropped = processor.dropped();
            let health = SharedGpuHealth::new();

            let ended = drive(
                processor,
                queues,
                &CancellationToken::new(),
                &health,
                &clock,
                &load,
            );

            let case = if in_begin {
                "in a begin"
            } else {
                "in a finish"
            };
            assert_eq!(ended, LoopEnd::Panicked, "{case}");
            let failure = health.failure().expect("the GPU is failed").to_string();
            assert!(
                failure.starts_with("GPU worker panicked: ")
                    && failure.contains(&format!("kernel asserted on width {panics_on}")),
                "{case}: {failure}"
            );
            let (mut lost, mut back) = (vec![answer(r4), answer(r8)], Vec::new());
            if in_begin {
                assert_eq!(phases(&seen), [Begin(4), Begin(8)], "{case}");
                back.push((lost.remove(0), 4));
            } else {
                assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4)], "{case}");
                back.push((lost.remove(1), 8));
            }
            assert_eq!(
                error_text(&processed(lost.remove(0)).0),
                format!("Compression failed: {failure}"),
                "{case}: the tile in the processor is lost"
            );
            back.extend([(answer(r12), 12), (answer(r16), 16)]);
            for (reply, width) in back {
                assert_eq!(returned(reply), (RgbaImage::new(width, 4), failure.clone()));
            }
            assert_eq!(load.in_flight(), 0, "{case}");
            assert_eq!(load.waiting(GpuLane::Demand), 0, "{case}");
            assert_eq!(load.waiting(GpuLane::Prefetch), 0, "{case}");
            assert!(!dropped.load(Ordering::SeqCst), "{case}: left undropped");
        }
    }

    /// The GPU failed from outside the loop (its device lost) while tiles
    /// are begun: the tile finishing is answered in its turn, then every
    /// tile still begun comes back with its image, whatever its lane, then
    /// the queue, and the processor is dropped. Catches: begun tiles
    /// finished on a dead device, or left unanswered.
    #[test]
    fn a_failure_from_outside_hands_back_the_begun_tiles_then_the_queue() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        // A demand tile, and prefetch tiles: one begun behind it, one
        // queued.
        let (demand_tx, prefetch_tx, queues) = lanes();
        let mut replies = vec![one(&demand_tx, &clock, 4)];
        replies.extend(queue(&prefetch_tx, &clock, &[8, 12]));
        drop((demand_tx, prefetch_tx));
        let health = SharedGpuHealth::new();
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_begin({
            let lost = health.clone();
            move |width| {
                if width == 8 {
                    lost.fail("lost");
                }
                Ok(())
            }
        });
        let dropped = processor.dropped();

        let ended = drive(
            processor,
            queues,
            &CancellationToken::new(),
            &health,
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::DeviceLost);
        assert_eq!(phases(&seen), [Begin(4), Begin(8), Finish(4), Abandon(8)]);
        let mut replies = replies.into_iter().map(answer);
        encoded(replies.next().unwrap());
        for (reply, width) in replies.zip([8, 12]) {
            assert_eq!(
                returned(reply),
                (RgbaImage::new(width, 4), "lost".to_string())
            );
        }
        assert!(dropped.load(Ordering::SeqCst));
    }

    /// A late tile hands back the demand tile begun behind it and the
    /// demand requests queued behind it, before it is answered; prefetch
    /// waits for the GPU, and one late tile does not fail it. Catches: a
    /// late tile that leaves demand waiting for the next, or hands prefetch
    /// back.
    #[test]
    fn a_late_tile_hands_back_the_demand_tile_begun_behind_and_the_demand_queue() {
        use Phase::{Abandon, Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let demand = queue(&demand_tx, &clock, &[4, 8, 16]);
        let prefetch = one(&prefetch_tx, &clock, 20);
        drop((demand_tx, prefetch_tx));
        let health = SharedGpuHealth::new();
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_finish({
            let clock = clock.clone();
            move |width| {
                if width == 4 {
                    clock.advance(LATE);
                }
                Ok(())
            }
        });

        let ended = drive(
            processor,
            queues,
            &CancellationToken::new(),
            &health,
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(8),
                Finish(4),
                Abandon(8),
                Begin(20),
                Finish(20)
            ]
        );
        let mut demand = demand.into_iter().map(answer);
        encoded(demand.next().unwrap());
        for (reply, width) in demand.zip([8, 16]) {
            assert_eq!(
                returned(reply),
                (
                    RgbaImage::new(width, 4),
                    "a GPU tile ahead of it missed its deadline".to_string()
                )
            );
        }
        encoded(answer(prefetch));
        assert!(!health.is_failed(), "one miss");
    }

    /// A late tile leaves the prefetch tile begun behind it, which is
    /// judged from the late tile's finish and so is in time, and leaves the
    /// prefetch queue; a demand request that came during it is handed
    /// back. Catches: a prefetch tile handed back or charged for the tile
    /// ahead of it.
    #[test]
    fn a_late_tile_leaves_the_prefetch_tile_begun_behind_it_and_the_prefetch_queue() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let first = one(&demand_tx, &clock, 4);
        let prefetch = queue(&prefetch_tx, &clock, &[12, 20]);
        drop(prefetch_tx);
        // Sent during tile 4: it was not there when tile 12 was begun.
        let (during, during_reply) = request(&clock, 16);
        let (mut during, mut demand_tx) = (Some(during), Some(demand_tx));
        let health = SharedGpuHealth::new();
        let (processor, seen) = TwoPhase::new();
        let deadlines = Arc::clone(&processor.deadlines);
        let processor = processor.on_finish({
            let clock = clock.clone();
            move |width| {
                if width == 4 {
                    let tx = demand_tx.take().expect("tile 4 finishes once");
                    tx.try_send(during.take().unwrap()).unwrap();
                    clock.advance(LATE);
                }
                Ok(())
            }
        });
        let t0 = clock.now();

        let ended = drive_while_the_processor_sends(
            processor,
            queues,
            &CancellationToken::new(),
            &health,
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(12),
                Finish(4),
                Finish(12),
                Begin(20),
                Finish(20)
            ]
        );
        assert_eq!(
            deadlines.lock().unwrap()[..2],
            [(4, t0 + RULE.deadline), (12, t0 + LATE + RULE.deadline)],
            "tile 12 is judged from tile 4's finish"
        );
        encoded(answer(first));
        assert_eq!(
            returned(answer(during_reply)).1,
            "a GPU tile ahead of it missed its deadline"
        );
        for reply in prefetch {
            encoded(answer(reply));
        }
        assert!(!health.is_failed(), "one miss");
    }

    /// The miss that is the third in a row fails the GPU with the misses'
    /// reason, hands back everything queued, answers its own tile and ends
    /// the loop; the processor is left undropped only when a miss ran late.
    /// Catches: a GPU never failed by misses, the queue left behind, a hung
    /// GPU's device dropped, a device that only failed in time leaked.
    #[test]
    fn three_misses_fail_the_gpu_hand_everything_back_and_end_the_loop() {
        for late in [true, false] {
            let clock = FakeClock::new();
            let (demand_tx, prefetch_tx, queues) = lanes();
            // Prefetch: a late tile hands nothing of it back.
            let replies = queue(&prefetch_tx, &clock, &[4, 8, 12, 16]);
            drop((demand_tx, prefetch_tx));
            let processor = FnProcessor({
                let clock = clock.clone();
                move |_: RgbaImage, _: &mut GpuTileTiming| {
                    if late {
                        clock.advance(LATE);
                        Ok(())
                    } else {
                        Err(DdsError::CompressionFailed(
                            "test: the readback failed".to_string(),
                        ))
                    }
                }
            });
            let (processor, probe) = released(processor);
            let health = SharedGpuHealth::new();

            let ended = drive(
                processor,
                queues,
                &CancellationToken::new(),
                &health,
                &clock,
                &idle_load(),
            );

            assert_eq!(ended, LoopEnd::Missed { hung: late }, "late {late}");
            let reason = if late {
                "3 tiles in a row missed the GPU's 2000 ms deadline".to_string()
            } else {
                "3 tiles in a row failed on the GPU, the last with: \
                 Compression failed: test: the readback failed"
                    .to_string()
            };
            assert_eq!(health.failure(), Some(reason.as_str()));
            let mut replies = replies.into_iter().map(answer);
            for reply in replies.by_ref().take(3) {
                assert_eq!(processed(reply).0.is_ok(), late, "each tile answered");
            }
            assert_eq!(
                returned(replies.next().unwrap()),
                (RgbaImage::new(16, 4), reason)
            );
            assert_eq!(probe.dropped(), !late, "late {late}");
        }
    }

    /// A request the queue-age valve hands back never reached the GPU: it
    /// is no miss, and it clears none. Two misses, the hand-back, then a
    /// third miss still fails the GPU. Catches: the valve counted as a miss
    /// (the GPU failed on it) or as a tile in time (the misses cleared).
    #[test]
    fn a_tile_handed_back_for_its_wait_is_not_a_miss() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        // Stamped now, sent during the second miss: past the deadline.
        let (waited, waited_reply) = request(&clock, 2);
        clock.advance(LATE);
        let replies = queue(&prefetch_tx, &clock, &[4, 8, 12]);
        drop(prefetch_tx);
        let (mut waited, mut demand_tx) = (Some(waited), Some(demand_tx));
        let started = Started::default();
        let processor = FnProcessor({
            let seen = Arc::clone(&started);
            move |image: RgbaImage, _: &mut GpuTileTiming| {
                seen.lock().unwrap().push(image.width());
                if image.width() == 8 {
                    let tx = demand_tx.take().expect("tile 8 is processed once");
                    tx.try_send(waited.take().unwrap()).unwrap();
                }
                Err(DdsError::CompressionFailed("test: failed".to_string()))
            }
        });
        let health = SharedGpuHealth::new();

        let ended = drive_while_the_processor_sends(
            processor,
            queues,
            &CancellationToken::new(),
            &health,
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Missed { hung: false });
        assert_eq!(*started.lock().unwrap(), [4, 8, 12], "the third miss is 12");
        assert_eq!(
            returned(answer(waited_reply)),
            (
                RgbaImage::new(2, 4),
                "waited 2001 ms in the queue, past the GPU's 2000 ms deadline".to_string()
            )
        );
        for reply in replies {
            assert!(processed(answer(reply)).0.is_err());
        }
        assert!(health.is_failed());
    }

    /// No demand caller waits longer than the deadline plus one tile:
    /// twelve requests queued together, each tile taking `TILE`, are
    /// processed while their wait is within the deadline, and every later
    /// one is handed back once the tile in progress ends. Catches: a valve
    /// that lets a request wait on behind slow tiles.
    #[test]
    fn the_valve_bounds_every_wait_to_the_deadline_plus_one_tile() {
        const TILE: Duration = Duration::from_millis(500);
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4; 12]);
        drop(tx);
        let calls = Arc::new(AtomicUsize::new(0));
        let ended = drive(
            taking(&clock, TILE, &calls),
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::Closed);
        let mut processed_waits = Vec::new();
        let mut handed_back = Vec::new();
        for reply in replies.into_iter().map(answer) {
            match reply {
                GpuEncodeReply::Processed { result, timing } => {
                    result.unwrap();
                    processed_waits.push(timing.queue_wait);
                }
                other => handed_back.push(returned(other).1),
            }
        }
        assert_eq!(
            processed_waits,
            [0, 500, 1000, 1500, 2000].map(Duration::from_millis),
            "processed while within the deadline"
        );
        assert_eq!(
            handed_back,
            vec!["waited 2500 ms in the queue, past the GPU's 2000 ms deadline"; 7],
            "every later one at the end of the tile in progress"
        );
        assert_eq!(clock.advanced(), RULE.deadline + TILE);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    /// Tiles in flight together are each judged from when they became the
    /// oldest: three tiles of 1.5 s each, overlapped, are all in time, each
    /// finish given its deadline from the finish ahead of it. Catches: a
    /// tile charged for the one ahead (late at 3 s), a deadline run from
    /// the taking.
    #[test]
    fn overlapped_tiles_are_judged_from_the_finish_ahead() {
        use Phase::{Begin, Finish};
        const TILE: Duration = Duration::from_millis(1500);
        let clock = FakeClock::new();
        let t0 = clock.now();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12]);
        drop(tx);
        let (processor, seen) = TwoPhase::new();
        let deadlines = Arc::clone(&processor.deadlines);
        let processor = processor.on_finish({
            let clock = clock.clone();
            move |_| {
                clock.advance(TILE);
                Ok(())
            }
        });
        let health = SharedGpuHealth::new();

        let ended = drive(
            processor,
            rx,
            &CancellationToken::new(),
            &health,
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(8),
                Finish(4),
                Begin(12),
                Finish(8),
                Finish(12)
            ]
        );
        assert_eq!(
            *deadlines.lock().unwrap(),
            [
                (4, t0 + RULE.deadline),
                (8, t0 + TILE + RULE.deadline),
                (12, t0 + TILE * 2 + RULE.deadline)
            ]
        );
        for reply in replies {
            encoded(answer(reply));
        }
        assert!(!health.is_failed());
    }

    /// Every queued request is begun demand first and finished in the
    /// order begun: depth one takes demand before the prefetch queue ahead
    /// of it; depth two begins the next tile from a queued request before
    /// it finishes the one in flight, never two prefetch tiles, and a
    /// demand request that arrives behind a prefetch tile waits for that
    /// one tile only. Catches: prefetch ahead of demand, a tile left
    /// waiting, two prefetch tiles on the GPU.
    #[test]
    fn queued_requests_are_begun_demand_first_and_finished_in_order() {
        use Phase::{Begin, Finish};
        // Depth one, prefetch queued before demand.
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let prefetch = queue(&prefetch_tx, &clock, &[4, 8]);
        let demand = one(&demand_tx, &clock, 12);
        drop((demand_tx, prefetch_tx));
        let (processor, started) = recording();
        let ended = drive(
            processor,
            queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(*started.lock().unwrap(), [12, 4, 8]);
        for reply in prefetch.into_iter().chain([demand]) {
            encoded(answer(reply));
        }

        // Depth two, prefetch queued before demand.
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let prefetch = queue(&prefetch_tx, &clock, &[4, 8]);
        let demand = one(&demand_tx, &clock, 12);
        drop((demand_tx, prefetch_tx));
        let (processor, seen) = TwoPhase::new();
        let ended = drive(
            processor,
            queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [
                Begin(12),
                Begin(4),
                Finish(12),
                Finish(4),
                Begin(8),
                Finish(8)
            ],
            "the second prefetch tile waits for the first"
        );
        for reply in prefetch.into_iter().chain([demand]) {
            encoded(answer(reply));
        }

        // Depth two, a demand request arriving behind a prefetch tile.
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let prefetch = queue(&prefetch_tx, &clock, &[4, 8]);
        drop(prefetch_tx);
        let (during, demand) = request(&clock, 12);
        let (mut during, mut demand_tx) = (Some(during), Some(demand_tx));
        let (processor, seen) = TwoPhase::new();
        let processor = processor.on_begin(move |width| {
            if width == 4 {
                let tx = demand_tx.take().expect("tile 4 is begun once");
                tx.try_send(during.take().unwrap()).unwrap();
            }
            Ok(())
        });
        let ended = drive_while_the_processor_sends(
            processor,
            queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [
                Begin(4),
                Begin(12),
                Finish(4),
                Begin(8),
                Finish(12),
                Finish(8)
            ],
            "the demand tile is begun behind the prefetch tile in flight"
        );
        for reply in prefetch.into_iter().chain([demand]) {
            encoded(answer(reply));
        }
    }

    /// A tile whose begin failed is answered with its error in its turn,
    /// after the tile ahead of it, and the tiles after it go on. Catches: a
    /// failed begin answered out of order, or ending the loop.
    #[test]
    fn a_tile_whose_begin_failed_is_answered_after_the_tile_ahead() {
        use Phase::{Begin, Finish};
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut replies = queue(&tx, &clock, &[4, 8, 12]).into_iter();
        drop(tx);
        let (r4, r8, r12) = (
            replies.next().unwrap(),
            Arc::new(std::sync::Mutex::new(replies.next().unwrap())),
            replies.next().unwrap(),
        );
        // Whether tile 8 was answered when tile 4 finished.
        let early = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (processor, seen) = TwoPhase::new();
        let processor = processor
            .on_begin(|width| {
                if width == 8 {
                    Err(DdsError::CompressionFailed("test: no buffer".to_string()))
                } else {
                    Ok(())
                }
            })
            .on_finish({
                let (r8, early) = (Arc::clone(&r8), Arc::clone(&early));
                move |width| {
                    if width == 4 {
                        let answered = r8.lock().unwrap().try_recv().is_ok();
                        early.store(answered, Ordering::SeqCst);
                    }
                    Ok(())
                }
            });

        let ended = drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            phases(&seen),
            [Begin(4), Begin(8), Finish(4), Begin(12), Finish(12)]
        );
        assert!(!early.load(Ordering::SeqCst), "not before tile 4");
        encoded(answer(r4));
        let r8 = Arc::into_inner(r8).unwrap().into_inner().unwrap();
        assert_eq!(
            error_text(&processed(answer(r8)).0),
            "Compression failed: test: no buffer"
        );
        encoded(answer(r12));
    }

    /// The software kernel's chains, one per request, each the size of its
    /// file. Catches: a request left unprocessed, a chain of the wrong
    /// size.
    #[test]
    fn every_queued_request_is_encoded() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let replies = queue(&tx, &clock, &[4, 8, 12, 16]);
        drop(tx);
        let ended = drive(
            SoftwareProcessor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );
        assert_eq!(ended, LoopEnd::Closed);
        let lengths: Vec<usize> = replies
            .into_iter()
            .map(|reply| processed(answer(reply)).0.unwrap().len())
            .collect();
        assert_eq!(lengths, [4, 8, 12, 16].map(file_len_of));
    }

    /// The loop times each tile on its clock: the queue wait from the
    /// request's stamp to its taking, `process` from its taking to its
    /// finish, the processor's own stages passed through; it gives the
    /// processor its deadline from when the tile became the oldest; and the
    /// chain is written after the header into the file the request
    /// brought, which comes back as the tile: one allocation, no copy.
    /// Catches: a wait measured from the wrong instant, a deadline from the
    /// taking of a tile behind another, a copied or reallocated file.
    #[test]
    fn the_loop_times_each_tile_and_writes_the_chain_in_place() {
        const TILE: Duration = Duration::from_millis(20);
        /// Takes `TILE`, sets its stages, fills the payload, and records
        /// its deadline and where it wrote.
        struct Timed {
            clock: FakeClock,
            seen: Arc<std::sync::Mutex<Vec<(Instant, usize, usize)>>>,
        }
        impl TileProcessor for Timed {
            fn process(
                &mut self,
                _image: RgbaImage,
                _format: DdsFormat,
                _levels: usize,
                deadline: Instant,
                timing: &mut GpuTileTiming,
                payload: &mut [u8],
            ) -> Result<(), DdsError> {
                self.clock.advance(TILE);
                timing.gpu_mips = Some(Duration::from_millis(1));
                timing.upload = Duration::from_millis(2);
                timing.gpu = Duration::from_millis(3);
                timing.readback = Duration::from_millis(4);
                payload.fill(0x5A);
                self.seen.lock().unwrap().push((
                    deadline,
                    payload.as_ptr() as usize,
                    payload.len(),
                ));
                Ok(())
            }
        }
        let clock = FakeClock::new();
        let t0 = clock.now();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let mut sent = Vec::new();
        for width in [4, 8, 12, 16] {
            let output = file(width, 4, 1);
            let at = output.as_ptr() as usize;
            let (request, reply) = GpuEncodeRequest::new(
                RgbaImage::new(width, 4),
                DdsFormat::BC1,
                1,
                output,
                t0,
                CancellationToken::new(),
            );
            tx.try_send(request).unwrap();
            sent.push((width, at, reply));
        }
        drop(tx);
        let seen = Arc::default();
        let processor = Timed {
            clock: clock.clone(),
            seen: Arc::clone(&seen),
        };

        let ended = drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        let header = crate::dds::layout::HEADER_LEN;
        let seen = seen.lock().unwrap();
        for (i, (width, at, reply)) in sent.into_iter().enumerate() {
            let (result, t) = processed(answer(reply));
            assert_eq!(t.queue_wait, TILE * i as u32, "position {i}");
            assert_eq!(t.process, TILE, "position {i}");
            assert_eq!(
                (t.gpu_mips, t.upload, t.gpu, t.readback),
                (
                    Some(Duration::from_millis(1)),
                    Duration::from_millis(2),
                    Duration::from_millis(3),
                    Duration::from_millis(4)
                ),
                "the processor's stages reach the caller"
            );
            let dds = result.unwrap();
            let len = file_len_of(width);
            assert_eq!(
                (dds.as_ptr() as usize, dds.len(), dds.capacity()),
                (at, len, len)
            );
            assert!(dds[..header] == file(width, 4, 1)[..header], "header kept");
            assert!(dds[header..].iter().all(|&b| b == 0x5A));
            assert_eq!(
                seen[i],
                (
                    t0 + TILE * i as u32 + RULE.deadline,
                    at + header,
                    len - header
                ),
                "position {i}: its deadline, and the payload written in place"
            );
        }
    }

    /// A tile counts as waiting on its unit until the worker has it in
    /// flight, and on every other path it stops waiting before its caller
    /// hears: skipped, its caller gone, handed back by the valve, failed at
    /// a shutdown, handed back on a failure. Catches: a place dropped before
    /// the tile is in flight (the unit would look idle between the two), or
    /// never dropped.
    #[test]
    fn a_reservation_is_released_once_in_flight_or_when_the_tile_ends_unbegun() {
        for path in [
            "begun",
            "skipped",
            "caller left",
            "waited out",
            "at a shutdown",
            "on a failure",
        ] {
            let clock = FakeClock::new();
            let load = idle_load();
            let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
            let (request, reply) = request(&clock, 4);
            let request = request.with_reservation(load.reserve(GpuLane::Demand));
            let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
            match path {
                "skipped" => request.cancel.cancel(),
                "caller left" => assert!(request.claim.abandon()),
                "waited out" => clock.advance(LATE),
                "at a shutdown" => shutdown.cancel(),
                "on a failure" => {
                    health.fail("lost");
                }
                _ => {}
            }
            tx.try_send(request).unwrap();
            drop(tx);
            assert_eq!(
                load.waiting(GpuLane::Demand),
                1,
                "{path}: routed, not taken"
            );
            // What the unit shows while the tile is begun.
            let in_begin = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (processor, _) = TwoPhase::new();
            let processor = processor.on_begin({
                let (load, in_begin) = (Arc::clone(&load), Arc::clone(&in_begin));
                move |_| {
                    in_begin
                        .lock()
                        .unwrap()
                        .push((load.waiting(GpuLane::Demand), load.in_flight()));
                    Ok(())
                }
            });

            drive(processor, rx, &shutdown, &health, &clock, &load);

            let begun = if path == "begun" {
                vec![(1, 1)]
            } else {
                vec![]
            };
            assert_eq!(
                *in_begin.lock().unwrap(),
                begun,
                "{path}: still waiting while it is begun, in flight already"
            );
            assert_eq!(load.waiting(GpuLane::Demand), 0, "{path}");
            assert_eq!(load.in_flight(), 0, "{path}");
            let answered = reply_kind(reply);
            let expected = match path {
                "begun" => "processed",
                "skipped" => "cancelled",
                "caller left" => "none",
                "waited out" | "on a failure" => "returned",
                _ => "failed",
            };
            assert_eq!(answered, expected, "{path}");
        }
    }

    /// What the loop left for a request, by kind: `processed` (a result
    /// that is a tile), `failed`, `returned`, `cancelled`, `yielded`, or
    /// `none` when it was dropped unanswered.
    fn reply_kind(mut reply: oneshot::Receiver<GpuEncodeReply>) -> &'static str {
        match reply.try_recv() {
            Ok(GpuEncodeReply::Processed { result: Ok(_), .. }) => "processed",
            Ok(GpuEncodeReply::Processed { result: Err(_), .. }) => "failed",
            Ok(GpuEncodeReply::Returned { .. }) => "returned",
            Ok(GpuEncodeReply::Cancelled) => "cancelled",
            Ok(GpuEncodeReply::Yielded(_)) => "yielded",
            Err(oneshot::error::TryRecvError::Closed) => "none",
            Err(oneshot::error::TryRecvError::Empty) => panic!("the reply is still owed"),
        }
    }

    /// The worker skips a request whose job was cancelled, answering it
    /// cancelled, and drops one whose caller left, answering nobody;
    /// neither reaches the processor. Catches: a cancelled job's tile
    /// encoded (#422), a request its caller left answered or encoded.
    #[test]
    fn the_worker_skips_cancelled_and_left_requests() {
        let clock = FakeClock::new();
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (cancelled, cancelled_reply) = request(&clock, 4);
        cancelled.cancel.cancel();
        let (left, left_reply) = request(&clock, 8);
        assert!(left.claim.abandon());
        tx.try_send(cancelled).unwrap();
        tx.try_send(left).unwrap();
        let next = one(&tx, &clock, 12);
        drop(tx);
        let (processor, started) = recording();

        let ended = drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(*started.lock().unwrap(), [12]);
        assert_eq!(reply_kind(cancelled_reply), "cancelled");
        assert_eq!(reply_kind(left_reply), "none");
        encoded(answer(next));
    }

    // -------------------------------------------------------------------------
    // Slotted requests, the loop on the test's thread
    // -------------------------------------------------------------------------

    /// A request of `width` on `tx` holding `slot`, written with its image
    /// and sealed as the channel seals it, stamped when its caller asked.
    fn send_slotted(
        tx: &mpsc::Sender<GpuEncodeRequest>,
        mut slot: crate::dds::gpu_upload::SlotClaim,
        width: u32,
    ) -> (
        oneshot::Receiver<GpuEncodeReply>,
        crate::dds::gpu_upload::SentSlot,
    ) {
        let image = varied(width, 4);
        slot.write(&image).expect("the slot is written");
        assert!(slot.seal(), "no demand caller waits for the slot");
        let (mut request, reply) = GpuEncodeRequest::new(
            image,
            DdsFormat::BC1,
            1,
            file(width, 4, 1),
            slot.asked_at(),
            CancellationToken::new(),
        );
        let sent = slot.sent();
        request.slot = Some(slot);
        tx.try_send(request).expect("channel has room");
        (reply, sent)
    }

    /// What the slots of `processor` said at each finish.
    fn states_at_each_finish(
        processor: SlottedProcessor,
    ) -> (
        SlottedProcessor,
        Arc<std::sync::Mutex<Vec<Vec<&'static str>>>>,
    ) {
        let slots = processor.upload_slots().expect("slotted");
        let states = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&states);
        let processor = processor.on_finish(move || seen.lock().unwrap().push(slots.states()));
        (processor, states)
    }

    /// A request whose caller wrote level 0 into its slot is begun from
    /// the slot (`begin_written`), never written by the worker, and its
    /// slot is published again once the tile is finished. Catches: the
    /// worker writing level 0 again, a slot kept after its tile.
    #[test]
    fn a_slotted_request_is_begun_written() {
        use crate::dds::gpu_upload::test_slots::Step::{Begin, Finish};
        let clock = FakeClock::new();
        let processor = SlottedProcessor::new().published();
        let slots = processor.upload_slots().expect("slotted");
        let (seen, steps) = (processor.seen(), processor.steps());
        let (processor, states) = states_at_each_finish(processor);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let asked = slot_at(&slots, GpuLane::Demand, clock.now());
        let (reply, _) = send_slotted(&tx, asked, 8);
        let behind = one(&tx, &clock, 4);
        drop(tx);

        let ended = drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert_eq!(
            *steps.lock().unwrap(),
            [Begin(8), Begin(4), Finish(8), Finish(4)]
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [Level0::Caller { matches: true }, Level0::Worker]
        );
        assert_eq!(
            states.lock().unwrap()[1],
            ["free", "free"],
            "slot 0 published again after tile 8"
        );
        encoded(answer(reply));
        encoded(answer(behind));
    }

    /// A slotted request the queue-age valve hands back frees its slot,
    /// which is free while the loop goes on. Catches: a handed-back
    /// request's slot kept until the loop ends.
    #[test]
    fn a_handed_back_request_frees_its_slot() {
        let clock = FakeClock::new();
        let processor = SlottedProcessor::new().published();
        let slots = processor.upload_slots().expect("slotted");
        let (processor, states) = states_at_each_finish(processor);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        // Asked for on the fake clock, which the worker judges its wait on.
        let asked = slot_at(&slots, GpuLane::Demand, clock.now());
        let (waited, _) = send_slotted(&tx, asked, 8);
        clock.advance(LATE);
        let behind = one(&tx, &clock, 4);
        drop(tx);

        drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(returned(answer(waited)).0.width(), 8);
        encoded(answer(behind));
        assert_eq!(*states.lock().unwrap(), [["free", "free"]]);
    }

    /// Two demand claims after a prefetch tile's: the second takes the
    /// prefetch tile's sent slot, so its queued request is void. The demand
    /// claims are returned, to be held while the loop runs.
    fn a_void_prefetch_request(
        slots: &Arc<crate::dds::gpu_upload::UploadSlots>,
        prefetch_tx: &mpsc::Sender<GpuEncodeRequest>,
    ) -> (
        oneshot::Receiver<GpuEncodeReply>,
        [crate::dds::gpu_upload::SlotClaim; 2],
    ) {
        let (reply, _) = send_slotted(prefetch_tx, slot_now(slots, GpuLane::Prefetch), 8);
        let demand = [
            slot_now(slots, GpuLane::Demand),
            slot_now(slots, GpuLane::Demand),
        ];
        (reply, demand)
    }

    /// A prefetch request whose slot went to a demand tile is answered
    /// `Yielded` with its image, file and place, and never begun. Catches:
    /// a void request begun on a slot it no longer has, or its place lost.
    #[test]
    fn a_void_request_is_answered_yielded_and_never_begun() {
        let clock = FakeClock::new();
        let load = idle_load();
        let processor = SlottedProcessor::new().published();
        let slots = processor.upload_slots().expect("slotted");
        let steps = processor.steps();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let image = varied(8, 4);
        let mut claim = slot_now(&slots, GpuLane::Prefetch);
        claim.write(&image).unwrap();
        assert!(claim.seal());
        let (mut request, reply) = GpuEncodeRequest::new(
            image,
            DdsFormat::BC1,
            1,
            file(8, 4, 1),
            claim.asked_at(),
            CancellationToken::new(),
        );
        request.slot = Some(claim);
        prefetch_tx
            .try_send(request.with_reservation(load.reserve(GpuLane::Prefetch)))
            .unwrap();
        let demand = [
            slot_now(&slots, GpuLane::Demand),
            slot_now(&slots, GpuLane::Demand),
        ];
        drop((demand_tx, prefetch_tx));

        let ended = drive(
            processor,
            queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &load,
        );

        assert_eq!(ended, LoopEnd::Closed);
        assert!(steps.lock().unwrap().is_empty(), "never begun");
        match answer(reply) {
            GpuEncodeReply::Yielded(tile) => {
                assert_eq!(tile.image, varied(8, 4));
                assert_eq!(tile.output.len(), file_len_of(8));
                assert!(tile.reservation.is_some(), "its place kept");
                assert_eq!(load.waiting(GpuLane::Prefetch), 1);
            }
            other => panic!("expected the tile to yield, got {other:?}"),
        }
        drop(demand);
    }

    /// A queued prefetch request, void (its slot gone to a demand tile) or
    /// held (a demand tile coming), fails once at a shutdown and comes back
    /// on a failure, and no slot is left behind. Catches: a void request
    /// answered twice or never, a slot leaked at the loop's end.
    #[test]
    fn a_void_or_held_request_is_failed_at_shutdown_and_handed_back_on_failure() {
        for (void, shut_down) in [(true, true), (true, false), (false, true), (false, false)] {
            let case = format!("void {void}, shut down {shut_down}");
            let clock = FakeClock::new();
            let processor = SlottedProcessor::new().published();
            let slots = processor.upload_slots().expect("slotted");
            let (demand_tx, prefetch_tx, queues) = lanes();
            let (reply, demand) = if void {
                let (reply, demand) = a_void_prefetch_request(&slots, &prefetch_tx);
                (reply, demand.into_iter().collect::<Vec<_>>())
            } else {
                let (reply, _) = send_slotted(&prefetch_tx, slot_now(&slots, GpuLane::Prefetch), 8);
                (reply, vec![slot_now(&slots, GpuLane::Demand)])
            };
            drop((demand_tx, prefetch_tx));
            let (shutdown, health) = (CancellationToken::new(), SharedGpuHealth::new());
            if shut_down {
                shutdown.cancel();
            } else {
                health.fail("lost");
            }

            drive(processor, queues, &shutdown, &health, &clock, &idle_load());

            let expected = if shut_down { "failed" } else { "returned" };
            assert_eq!(reply_kind(reply), expected, "{case}");
            drop(demand);
            assert_eq!(slots.states(), ["gone", "gone"], "{case}: none left held");
        }
    }

    /// A held prefetch request whose job was cancelled, its caller gone,
    /// is taken at once and dropped with its place, never begun. Catches:
    /// a cancelled tile's place counted until the demand tile has gone.
    #[test]
    fn a_cancelled_held_request_is_dropped_with_its_place() {
        let clock = FakeClock::new();
        let load = idle_load();
        let processor = SlottedProcessor::new().published();
        let slots = processor.upload_slots().expect("slotted");
        let steps = processor.steps();
        let (demand_tx, prefetch_tx, queues) = lanes();
        let mut claim = slot_now(&slots, GpuLane::Prefetch);
        claim.write(&RgbaImage::new(8, 4)).unwrap();
        assert!(claim.seal());
        let (mut request, reply) = request(&clock, 8);
        let sent = claim.sent();
        request.slot = Some(claim);
        let (cancel, left) = (request.cancel.clone(), request.claim.clone());
        prefetch_tx
            .try_send(request.with_reservation(load.reserve(GpuLane::Prefetch)))
            .unwrap();
        // Held: a demand tile is coming.
        let demand = slot_now(&slots, GpuLane::Demand);
        // The caller leaves as a cancel makes it leave.
        cancel.cancel();
        assert!(left.abandon());
        sent.caller_left();
        drop((demand_tx, prefetch_tx));

        drive(
            processor,
            queues,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &load,
        );

        assert!(steps.lock().unwrap().is_empty(), "never begun");
        assert_eq!(reply_kind(reply), "cancelled");
        assert_eq!(load.waiting(GpuLane::Prefetch), 0, "its place dropped");
        drop(demand);
    }

    /// A tile begun whose caller is gone is finished all the same,
    /// answering nobody, and its slot comes back for the next tile.
    /// Catches: a begun tile abandoned, its slot lost.
    #[test]
    fn a_begun_tile_whose_caller_is_gone_is_finished_and_its_slot_comes_back() {
        use crate::dds::gpu_upload::test_slots::Step::{Begin, Finish};
        let clock = FakeClock::new();
        let processor = SlottedProcessor::new().published();
        let slots = processor.upload_slots().expect("slotted");
        let steps = processor.steps();
        let (processor, states) = states_at_each_finish(processor);
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let asked = slot_at(&slots, GpuLane::Demand, clock.now());
        let (gone, _) = send_slotted(&tx, asked, 8);
        drop(gone);
        let behind = one(&tx, &clock, 4);
        drop(tx);

        drive(
            processor,
            rx,
            &CancellationToken::new(),
            &SharedGpuHealth::new(),
            &clock,
            &idle_load(),
        );

        assert_eq!(
            *steps.lock().unwrap(),
            [Begin(8), Begin(4), Finish(8), Finish(4)]
        );
        assert_eq!(states.lock().unwrap()[1], ["free", "free"]);
        encoded(answer(behind));
    }

    // -------------------------------------------------------------------------
    // The drain and the slots' close
    // -------------------------------------------------------------------------

    /// The drain closes both lanes, then answers every request in either
    /// until no sender holds a permit: those buffered, and those sent into
    /// a permit reserved before the close, on either lane (#464); a send
    /// without a permit is refused. Catches: a lane left open while the
    /// other drains, a late request left in a channel nobody reads, its
    /// caller waiting forever. (Whether the drain waits for a permit still
    /// unused when its lane looks empty is a race between threads: the
    /// system test `shutdown_answers_a_request_sent_while_the_queue_drains`
    /// keeps it.)
    #[test]
    fn the_drain_answers_a_request_sent_into_a_permit_reserved_before_the_close() {
        let clock = FakeClock::new();
        let (demand_tx, prefetch_tx, mut queues) = lanes();
        let _first = one(&demand_tx, &clock, 4);
        let mut permits = Some((
            demand_tx.clone().try_reserve_owned().expect("room"),
            prefetch_tx.clone().try_reserve_owned().expect("room"),
        ));
        // A sender with no permit: its send after the close is refused.
        let spare = prefetch_tx.clone();
        let (refused, _r16) = request(&clock, 16);
        let mut refused = Some(refused);
        drop((demand_tx, prefetch_tx));
        let (late_demand, _r12) = request(&clock, 12);
        let (late_prefetch, _r8) = request(&clock, 8);
        let mut late = Some((late_demand, late_prefetch));
        let mut seen = Vec::new();

        let answered = queues.drain(|request| {
            seen.push(request.image.width());
            // Sent after the close, into the permits reserved before it.
            if let (Some((demand, prefetch)), Some((d, p))) = (permits.take(), late.take()) {
                drop(demand.send(d));
                drop(prefetch.send(p));
                let closed = spare.try_send(refused.take().unwrap());
                assert!(
                    matches!(closed, Err(mpsc::error::TrySendError::Closed(_))),
                    "both lanes are closed before the first answer"
                );
            }
        });

        assert_eq!((answered, seen), (3, vec![4, 12, 8]));
    }

    /// A worker that unwinds is gone without a shutdown: closing its slots
    /// fails the GPU first, and every later claim is refused with that.
    /// Catches: callers waiting for a slot from a worker that died.
    #[test]
    fn closing_the_slots_on_an_unwind_fails_the_gpu() {
        use crate::dds::gpu_upload::ClaimRefused;
        let clock = FakeClock::new();
        let (slots, _) = slots_and_coming();
        let health = SharedGpuHealth::new();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _closing = super::inner::CloseSlots {
                slots: Some(Arc::clone(&slots)),
                health: health.clone(),
            };
            panic!("test: the worker unwinds");
        }));
        assert!(unwound.is_err());
        assert_eq!(health.failure(), Some("GPU worker stopped unexpectedly"));
        assert!(matches!(
            futures::FutureExt::now_or_never(slots.claim(GpuLane::Demand, clock.now())),
            Some(Err(ClaimRefused::Closed(reason))) if reason == "GPU worker stopped unexpectedly"
        ));
    }

    /// The loop's end closes its slots with the GPU's failure, or with the
    /// shutdown when the GPU is healthy, answering a caller already waiting
    /// and every later one; the health is left as it was. Catches: a waiter
    /// never answered, a healthy GPU failed at its shutdown.
    #[test]
    fn closing_the_slots_answers_with_the_failure_or_the_shutdown() {
        use crate::dds::gpu_upload::ClaimRefused;
        for failure in [None, Some("lost")] {
            let clock = FakeClock::new();
            let (slots, _) = slots_and_coming();
            let held = [
                slot_now(&slots, GpuLane::Demand),
                slot_now(&slots, GpuLane::Demand),
            ];
            let health = SharedGpuHealth::new();
            if let Some(reason) = failure {
                health.fail(reason);
            }
            let mut waiting = Box::pin(slots.claim(GpuLane::Demand, clock.now()));
            assert!(futures::FutureExt::now_or_never(waiting.as_mut()).is_none());

            drop(super::inner::CloseSlots {
                slots: Some(Arc::clone(&slots)),
                health: health.clone(),
            });

            let reason = failure.unwrap_or("GPU worker shut down");
            assert!(
                matches!(
                    futures::FutureExt::now_or_never(waiting),
                    Some(Err(ClaimRefused::Closed(r))) if r == reason
                ),
                "{failure:?}: the waiter"
            );
            assert!(
                matches!(
                    futures::FutureExt::now_or_never(slots.claim(GpuLane::Prefetch, clock.now())),
                    Some(Err(ClaimRefused::Closed(r))) if r == reason
                ),
                "{failure:?}: a later claim"
            );
            assert_eq!(health.failure(), failure);
            drop(held);
        }
    }

    // -------------------------------------------------------------------------
    // The channel's side, the test playing the worker
    // -------------------------------------------------------------------------

    type SlotTargets = [Arc<crate::dds::gpu_upload::test_slots::VecTarget>; 2];

    /// Two published slots whose writes the test can read, and the targets.
    fn slots_with_targets() -> (Arc<crate::dds::gpu_upload::UploadSlots>, SlotTargets) {
        let slots = crate::dds::gpu_upload::UploadSlots::new(2);
        let targets: SlotTargets = Default::default();
        for (index, target) in targets.iter().enumerate() {
            slots.publish(index, Arc::clone(target) as _);
        }
        (slots, targets)
    }

    /// A channel of `lane` on `tx` and `clock`, with `slots`.
    fn slotted_channel(
        tx: mpsc::Sender<GpuEncodeRequest>,
        clock: &FakeClock,
        slots: &Arc<crate::dds::gpu_upload::UploadSlots>,
        lane: GpuLane,
    ) -> GpuEncoderChannel {
        handle(tx)
            .on_lane(lane)
            .with_clock(clock.shared())
            .with_upload_slots(Some(Arc::clone(slots)))
    }

    /// Polls `future` once, with a waker that does nothing.
    fn poll_once<F: std::future::Future + ?Sized>(
        future: std::pin::Pin<&mut F>,
    ) -> Option<F::Output> {
        futures::FutureExt::now_or_never(future)
    }

    /// A caller's wait for an upload slot ends by its job's cancel, the
    /// GPU's failure (before or during the wait), the slots' close, or the
    /// queue-age valve at its turn; a channel without slots claims none,
    /// and a free slot is claimed at once. Catches: a caller left waiting
    /// on a failed GPU whose stuck worker never closes the slots (#529), a
    /// cancel that waits on, a demand tile past the deadline given a slot
    /// to write (#486).
    #[test]
    fn a_slot_claim_ends_by_cancel_failure_close_or_valve() {
        let clock = FakeClock::new();
        let ends_by = |end: &str| {
            let (slots, _) = slots_with_targets();
            let mut first = Some(slot_now(&slots, GpuLane::Demand));
            let second = slot_now(&slots, GpuLane::Demand);
            let (tx, _rx) = mpsc::channel(2);
            let channel = slotted_channel(tx, &clock, &slots, GpuLane::Demand);
            let cancel = CancellationToken::new();
            let mut claim = Box::pin(channel.claim_slot(&cancel));
            assert!(poll_once(claim.as_mut()).is_none(), "{end}: waits");
            assert_eq!(slots.waiters(GpuLane::Demand), 1, "{end}");
            match end {
                "cancel" => cancel.cancel(),
                "failure" => {
                    channel.health().fail("lost");
                }
                "close" => slots.close("closed"),
                "valve" => {
                    // Its turn comes past the deadline.
                    slots.judge_waits(RULE, clock.shared());
                    clock.advance(LATE);
                    drop(first.take());
                }
                _ => unreachable!(),
            }
            let outcome = poll_once(claim.as_mut());
            drop(claim);
            assert_eq!(slots.waiters(GpuLane::Demand), 0, "{end}: out of the queue");
            drop((first, second));
            outcome.unwrap_or_else(|| panic!("{end}: answered"))
        };
        assert!(matches!(ends_by("cancel"), SlotOutcome::Cancelled));
        assert!(matches!(ends_by("failure"), SlotOutcome::Refused(r) if r == "lost"));
        assert!(matches!(ends_by("close"), SlotOutcome::Refused(r) if r == "closed"));
        assert!(matches!(
            ends_by("valve"),
            SlotOutcome::WaitedOut(r)
                if r == "waited 2001 ms for an upload slot, past the GPU's 2000 ms deadline"
        ));

        // Failed before the call: refused at once, never queued.
        let (slots, _) = slots_with_targets();
        let channel = slotted_channel(mpsc::channel(2).0, &clock, &slots, GpuLane::Demand);
        channel.health().fail("lost");
        let outcome = poll_once(std::pin::pin!(channel.claim_slot(&CancellationToken::new())));
        assert!(matches!(outcome, Some(SlotOutcome::Refused(r)) if r == "lost"));
        assert_eq!(slots.states(), ["free", "free"]);

        // A free slot at once; none without slots.
        let channel = slotted_channel(mpsc::channel(2).0, &clock, &slots, GpuLane::Prefetch);
        let outcome = poll_once(std::pin::pin!(channel.claim_slot(&CancellationToken::new())));
        assert!(matches!(outcome, Some(SlotOutcome::Claimed(_))));
        let channel = handle(mpsc::channel(2).0);
        let outcome = poll_once(std::pin::pin!(channel.claim_slot(&CancellationToken::new())));
        assert!(matches!(outcome, Some(SlotOutcome::NoSlots)));
    }

    /// A demand caller's claim, polled by a port during a prefetch tile's
    /// write, and what it was granted.
    #[derive(Default)]
    struct DemandClaim {
        claim: std::sync::Mutex<
            Option<
                futures::future::BoxFuture<
                    'static,
                    Result<crate::dds::gpu_upload::SlotClaim, crate::dds::gpu_upload::ClaimRefused>,
                >,
            >,
        >,
        granted: std::sync::Mutex<Option<crate::dds::gpu_upload::SlotClaim>>,
    }

    impl DemandClaim {
        /// A demand caller asks `slots` for a slot when the port next runs.
        fn asks(&self, slots: &Arc<crate::dds::gpu_upload::UploadSlots>, clock: &FakeClock) {
            let (slots, at) = (Arc::clone(slots), clock.now());
            *self.claim.lock().unwrap() =
                Some(Box::pin(
                    async move { slots.claim(GpuLane::Demand, at).await },
                ));
        }

        /// Polls the claim once, keeping what it was granted.
        fn poll(&self) {
            let mut claim = self.claim.lock().unwrap();
            if let Some(answer) = claim.as_mut().and_then(|c| poll_once(c.as_mut())) {
                *self.granted.lock().unwrap() = Some(answer.expect("the slots are open"));
                *claim = None;
            }
        }

        /// The slot granted to the demand caller, if any yet.
        fn granted(&self) -> Option<crate::dds::gpu_upload::SlotClaim> {
            self.poll();
            self.granted.lock().unwrap().take()
        }
    }

    /// A port that polls a demand caller's claim before it runs the work:
    /// the slot is wanted back before the write starts.
    #[derive(Default)]
    struct ClaimFirst(DemandClaim);

    impl BlockingWork for ClaimFirst {
        type Error = std::convert::Infallible;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            self.0.poll();
            Box::pin(std::future::ready(Ok(work())))
        }
    }

    /// A port that runs the work, then polls a demand caller's claim: the
    /// slot is wanted back after the write, before the seal. With
    /// `cancel`, each run after the first cancels it after the work.
    #[derive(Default)]
    struct ClaimAfter {
        demand: DemandClaim,
        cancel: Option<CancellationToken>,
        runs: AtomicUsize,
    }

    impl BlockingWork for ClaimAfter {
        type Error = std::convert::Infallible;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            let done = work();
            self.demand.poll();
            if let (Some(cancel), 1..) = (&self.cancel, self.runs.fetch_add(1, Ordering::SeqCst)) {
                cancel.cancel();
            }
            Box::pin(std::future::ready(Ok(done)))
        }
    }

    /// A port that keeps each work for the test to run later.
    #[derive(Default)]
    struct Deferred(std::sync::Mutex<Vec<Box<dyn FnOnce() + Send>>>);

    impl Deferred {
        /// Runs every work kept.
        fn run_all(&self) {
            for work in std::mem::take(&mut *self.0.lock().unwrap()) {
                work();
            }
        }
    }

    impl BlockingWork for Deferred {
        type Error = &'static str;

        fn run<R>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> futures::future::BoxFuture<'static, Result<R, Self::Error>>
        where
            R: Send + 'static,
        {
            let (done, result) = oneshot::channel();
            self.0.lock().unwrap().push(Box::new(move || {
                let _ = done.send(work());
            }));
            Box::pin(async move { result.await.map_err(|_| "the port dropped the work") })
        }
    }

    /// Answers the request with its own file, encoded, as the worker does.
    fn encode_reply(request: GpuEncodeRequest) {
        request.answer_as_worker(|_, output| GpuEncodeReply::Processed {
            result: Ok(output),
            timing: GpuTileTiming::default(),
        });
    }

    /// A prefetch tile in flight on one of `slots`: the other slot is the
    /// only one free, and prefetch may claim it.
    fn a_prefetch_tile_in_flight(slots: &Arc<crate::dds::gpu_upload::UploadSlots>) {
        let mut slot = slot_now(slots, GpuLane::Prefetch);
        slot.write(&RgbaImage::new(4, 4)).unwrap();
        assert!(slot.seal());
        slot.secure().expect("not taken").take_over();
    }

    /// The sample of `channel`'s stats so far.
    fn sample(channel: &GpuEncoderChannel) -> crate::dds::gpu_stats::GpuSample {
        channel
            .stats()
            .take_sample()
            .expect("something was counted")
    }

    /// A tile through the one operation with a slot: claimed, level 0
    /// written into it on the port, sealed and sent, the request stamped
    /// when its caller asked; the answer is the tile. Without slots the
    /// port is never asked and the image goes with the request. Catches: a
    /// write left to the worker, a wait timed from the send.
    #[test]
    fn a_tile_is_claimed_written_sent_and_answered() {
        let clock = FakeClock::new();
        let (slots, targets) = slots_with_targets();
        let (tx, mut rx) = mpsc::channel(2);
        let channel = slotted_channel(tx, &clock, &slots, GpuLane::Demand);
        let cancel = CancellationToken::new();
        let asked_at = clock.now();
        let mut tile = sending(&channel, tile_for(12), &cancel, &Inline);
        assert!(poll_once(tile.as_mut()).is_none(), "awaits the worker");
        let mut request = rx.try_recv().expect("sent");
        assert_eq!(request.sent_at, asked_at, "its wait runs from the claim");
        let slot = request.slot.take().expect("sent with its slot");
        assert_eq!(targets[slot.index()].0.lock().unwrap().len(), 12 * 4 * 4);
        assert_eq!(channel.stats().depth(), 1);
        drop(slot);
        encode_reply(request);
        let end = poll_once(tile.as_mut())
            .expect("answered")
            .unwrap()
            .unwrap();
        assert!(matches!(end, TileEnd::Encoded(file) if file.len() == file_len_of(12)));
        assert_eq!((sample(&channel).tiles(), channel.stats().depth()), (1, 0));
        assert_eq!(slots.states(), ["free", "free"]);

        // No slots: the port cannot run work, and is never asked.
        let (tx, mut rx) = mpsc::channel(2);
        let channel = handle(tx).with_clock(clock.shared());
        let mut tile = sending(&channel, tile_for(8), &cancel, &NoThread);
        assert!(poll_once(tile.as_mut()).is_none());
        let request = rx.try_recv().expect("sent");
        assert!(request.slot.is_none());
        assert_eq!(request.image.width(), 8, "the image goes with the request");
        encode_reply(request);
        let end = poll_once(tile.as_mut())
            .expect("answered")
            .unwrap()
            .unwrap();
        assert!(matches!(end, TileEnd::Encoded(_)));
    }

    /// A tile with no slot to write ends without anything sent: failed when
    /// the worker was shut down, the CPU's when the GPU failed or the tile
    /// waited out (counted `fallback`), cancelled when its job was (the
    /// cancel rule over a refusal); a port that cannot run the write is the
    /// port's error, counted `failed`, and a write that fails is the CPU's
    /// and fails the GPU. Each leaves no slot held. Catches: a refusal
    /// counted as a tile, a broken slot that never trips the health.
    #[test]
    fn a_tile_with_no_slot_to_write_ends_unsent() {
        let clock = FakeClock::new();
        for case in [
            "shut down",
            "failed",
            "failed, job cancelled",
            "waited out",
            "no thread",
            "write fails",
        ] {
            let (slots, _) = if case == "write fails" {
                let slots = crate::dds::gpu_upload::UploadSlots::new(2);
                for index in 0..2 {
                    slots.publish(index, Arc::new(FailingWrite));
                }
                (slots, Default::default())
            } else {
                slots_with_targets()
            };
            let (tx, mut rx) = mpsc::channel(2);
            let shutdown = CancellationToken::new();
            let channel = GpuEncoderChannel::new(tx, SharedGpuHealth::new(), shutdown.clone())
                .with_clock(clock.shared())
                .with_upload_slots(Some(Arc::clone(&slots)));
            let cancel = CancellationToken::new();
            let mut held = Vec::new();
            match case {
                "shut down" => {
                    shutdown.cancel();
                    slots.close("GPU worker shut down");
                }
                "failed" => {
                    channel.health().fail("lost");
                }
                "failed, job cancelled" => {
                    channel.health().fail("lost");
                    cancel.cancel();
                }
                "waited out" => {
                    slots.judge_waits(RULE, clock.shared());
                    held = vec![
                        slot_now(&slots, GpuLane::Demand),
                        slot_now(&slots, GpuLane::Demand),
                    ];
                }
                _ => {}
            }
            let end = match case {
                "no thread" => {
                    let mut tile = sending(&channel, tile_for(12), &cancel, &NoThread);
                    let end = poll_once(tile.as_mut()).expect("at once");
                    assert_eq!(end.err(), Some("no blocking thread"), "{case}");
                    None
                }
                _ => {
                    let mut tile = sending(&channel, tile_for(12), &cancel, &Inline);
                    let first = poll_once(tile.as_mut());
                    let end = match first {
                        Some(end) => end,
                        None => {
                            // Waiting: its turn comes past the deadline.
                            clock.advance(LATE);
                            held.remove(0);
                            poll_once(tile.as_mut()).expect("answered at its turn")
                        }
                    };
                    match end {
                        Ok(end) => Some(end),
                        Err(never) => match never {},
                    }
                }
            };
            assert!(rx.try_recv().is_err(), "{case}: nothing sent");
            let counted = sample(&channel);
            match (case, end) {
                ("shut down", Some(Err(e))) => {
                    assert_eq!(e.to_string(), "Compression failed: GPU worker shut down");
                    assert_eq!(counted.failed, 1);
                }
                (
                    "failed",
                    Some(Ok(TileEnd::Cpu {
                        why: CpuWhy::HandedBack(r),
                        ..
                    })),
                ) => {
                    assert_eq!(r, "lost");
                    assert_eq!(counted.fallback, 1);
                }
                ("failed, job cancelled", Some(Ok(TileEnd::Cancelled))) => {
                    assert_eq!((counted.cancelled, counted.fallback), (1, 0));
                }
                (
                    "waited out",
                    Some(Ok(TileEnd::Cpu {
                        why: CpuWhy::HandedBack(r),
                        ..
                    })),
                ) => {
                    assert_eq!(
                        r,
                        "waited 2001 ms for an upload slot, past the GPU's 2000 ms deadline"
                    );
                    assert_eq!(counted.fallback, 1);
                    let free = slots.states().iter().filter(|s| **s == "free").count();
                    assert_eq!(free, 1, "the slot it waited for is free for the next");
                }
                ("no thread", None) => assert_eq!(counted.failed, 1),
                (
                    "write fails",
                    Some(Ok(TileEnd::Cpu {
                        why: CpuWhy::HandedBack(r),
                        ..
                    })),
                ) => {
                    assert!(r.starts_with("an upload slot could not be written"), "{r}");
                    assert_eq!(channel.health().failure(), Some(r.as_str()));
                    assert_eq!(counted.fallback, 1);
                }
                (case, end) => panic!("{case}: {end:?}"),
            }
            assert_eq!(channel.stats().depth(), 0, "{case}");
            drop(held);
            if case != "shut down" {
                assert_eq!(slots.states(), ["free", "free"], "{case}: no slot held");
            }
        }
    }

    /// An upload target that cannot be written.
    struct FailingWrite;

    impl crate::dds::gpu_upload::UploadTarget for FailingWrite {
        fn write(&self, _image: &RgbaImage) -> Result<(), DdsError> {
            Err(DdsError::CompressionFailed("test: unmapped".to_string()))
        }
    }

    /// A prefetch tile whose slot a demand caller wants yields it, before
    /// the write (nothing written) or at the seal (written, not sent), and
    /// on a `Yielded` reply (its slot taken while queued): each time it is
    /// counted `yielded`, keeps its place and its depth, claims again once
    /// no demand tile is coming, and is encoded once. Catches: a yielded
    /// tile lost, counted twice in the depth, or its place dropped.
    #[test]
    fn a_prefetch_tile_yields_its_slot_and_claims_again() {
        for when in ["before the write", "at the seal", "while queued"] {
            let clock = FakeClock::new();
            let load = idle_load();
            let (slots, targets) = slots_with_targets();
            a_prefetch_tile_in_flight(&slots);
            let (tx, mut rx) = mpsc::channel(2);
            let channel = slotted_channel(tx, &clock, &slots, GpuLane::Prefetch);
            let cancel = CancellationToken::new();
            let (first, after) = (ClaimFirst::default(), ClaimAfter::default());
            let mut tile = TileForGpu {
                reservation: Some(load.reserve(GpuLane::Prefetch)),
                ..tile_for(12)
            };
            tile.image = varied(12, 4);
            let mut tile = match when {
                "before the write" => {
                    first.0.asks(&slots, &clock);
                    sending(&channel, tile, &cancel, &first)
                }
                "at the seal" => {
                    after.demand.asks(&slots, &clock);
                    sending(&channel, tile, &cancel, &after)
                }
                _ => sending(&channel, tile, &cancel, &Inline),
            };
            assert!(poll_once(tile.as_mut()).is_none(), "{when}");
            let demand = match when {
                "before the write" => first.0.granted(),
                "at the seal" => after.demand.granted(),
                _ => {
                    // Queued: a demand caller takes its sent slot, and the
                    // worker answers the void request.
                    let demand = slot_now(&slots, GpuLane::Demand);
                    let mut request = rx.try_recv().expect("sent");
                    let slot = request.slot.take().expect("with its slot");
                    assert!(slot.secure().is_err(), "the slot went to demand");
                    let _ = request.response.send(GpuEncodeReply::Yielded(YieldedTile {
                        image: request.image,
                        output: request.output,
                        reservation: request.reservation,
                    }));
                    assert!(poll_once(tile.as_mut()).is_none(), "{when}: claims again");
                    Some(demand)
                }
            };
            let demand = demand.unwrap_or_else(|| panic!("{when}: the demand caller has a slot"));
            assert!(rx.try_recv().is_err(), "{when}: nothing more sent");
            let written = targets[demand.index()].0.lock().unwrap().len();
            let expected = if when == "before the write" {
                0
            } else {
                12 * 4 * 4
            };
            assert_eq!(written, expected, "{when}: what the prefetch tile wrote");
            assert_eq!(load.waiting(GpuLane::Prefetch), 1, "{when}: its place kept");
            assert_eq!(channel.stats().depth(), 1, "{when}: in the depth once");

            // The demand tile gone, the prefetch tile claims, writes, sends.
            drop(demand);
            assert!(poll_once(tile.as_mut()).is_none(), "{when}");
            let request = rx
                .try_recv()
                .unwrap_or_else(|_| panic!("{when}: sent again"));
            assert_eq!(request.image, varied(12, 4), "{when}");
            encode_reply(request);
            let end = poll_once(tile.as_mut())
                .expect("answered")
                .unwrap()
                .unwrap();
            assert!(matches!(end, TileEnd::Encoded(_)), "{when}");
            let counted = sample(&channel);
            assert_eq!((counted.yielded, counted.tiles()), (1, 1), "{when}");
            drop(tile);
            assert_eq!(load.waiting(GpuLane::Prefetch), 0, "{when}");
        }
    }

    /// A tile that yields twice is encoded once, counted `yielded` twice;
    /// one cancelled during its second write ends cancelled. Catches: a
    /// second yield lost, a cancel after a yield ignored.
    #[test]
    fn a_tile_that_yields_twice_or_is_cancelled_after_a_yield() {
        for cancelled in [false, true] {
            let clock = FakeClock::new();
            let (slots, _) = slots_with_targets();
            a_prefetch_tile_in_flight(&slots);
            let (tx, mut rx) = mpsc::channel(2);
            let channel = slotted_channel(tx, &clock, &slots, GpuLane::Prefetch);
            let cancel = CancellationToken::new();
            let port = ClaimAfter {
                cancel: cancelled.then(|| cancel.clone()),
                ..ClaimAfter::default()
            };
            port.demand.asks(&slots, &clock);
            let mut tile = sending(&channel, tile_for(12), &cancel, &port);
            assert!(poll_once(tile.as_mut()).is_none());
            drop(port.demand.granted().expect("the first demand tile's slot"));
            if !cancelled {
                port.demand.asks(&slots, &clock);
            }
            let first = poll_once(tile.as_mut());
            let end = match first {
                Some(end) => end.unwrap().unwrap(),
                None => {
                    drop(
                        port.demand
                            .granted()
                            .expect("the second demand tile's slot"),
                    );
                    assert!(poll_once(tile.as_mut()).is_none());
                    encode_reply(rx.try_recv().expect("sent at last"));
                    poll_once(tile.as_mut())
                        .expect("answered")
                        .unwrap()
                        .unwrap()
                }
            };
            let counted = sample(&channel);
            if cancelled {
                assert!(matches!(end, TileEnd::Cancelled), "{end:?}");
                assert_eq!((counted.yielded, counted.cancelled), (1, 1));
                assert!(rx.try_recv().is_err(), "never sent");
            } else {
                assert!(matches!(end, TileEnd::Encoded(_)), "{end:?}");
                assert_eq!((counted.yielded, counted.tiles()), (2, 1));
            }
            assert_eq!(channel.stats().depth(), 0);
        }
    }

    /// Tiles waiting for a slot are in the queue depth, and leave it when
    /// their jobs are cancelled, each counted once. Catches: a backlog that
    /// does not show while tiles wait for slots.
    #[test]
    fn tiles_waiting_for_a_slot_are_in_the_depth_until_cancelled() {
        let clock = FakeClock::new();
        let (slots, _) = slots_with_targets();
        let held = [
            slot_now(&slots, GpuLane::Demand),
            slot_now(&slots, GpuLane::Demand),
        ];
        let (tx, _rx) = mpsc::channel(2);
        let channel = slotted_channel(tx, &clock, &slots, GpuLane::Demand);
        let cancel = CancellationToken::new();
        let mut tiles: Vec<_> = [4, 8, 12]
            .map(|width| sending(&channel, tile_for(width), &cancel, &Inline))
            .into_iter()
            .collect();
        for tile in &mut tiles {
            assert!(poll_once(tile.as_mut()).is_none());
        }
        assert_eq!(channel.stats().depth(), 3);
        cancel.cancel();
        for tile in &mut tiles {
            let end = poll_once(tile.as_mut()).expect("left").unwrap().unwrap();
            assert!(matches!(end, TileEnd::Cancelled));
        }
        assert_eq!(channel.stats().depth(), 0);
        assert_eq!(sample(&channel).cancelled, 3);
        drop(held);
    }

    /// A tile dropped while it waits for a slot, while it waits to claim
    /// again after a yield, or during its write (the port's work running
    /// later) leaves nothing: not in the slots' queue, not in the depth,
    /// not waiting on its unit, and its slot free once the work ends; one
    /// dropped once sent and queued frees its slot at once. Catches: a
    /// dropped tile's slot, place or depth leaked.
    #[test]
    fn a_tile_dropped_at_any_step_leaves_nothing() {
        for when in [
            "waiting for a slot",
            "waiting to claim again",
            "during its write",
        ] {
            let clock = FakeClock::new();
            let load = idle_load();
            let (slots, _) = slots_with_targets();
            let (tx, _rx) = mpsc::channel(2);
            let lane = if when == "waiting to claim again" {
                GpuLane::Prefetch
            } else {
                GpuLane::Demand
            };
            let channel = slotted_channel(tx, &clock, &slots, lane);
            let cancel = CancellationToken::new();
            let tile = TileForGpu {
                reservation: Some(load.reserve(lane)),
                ..tile_for(12)
            };
            let (deferred, first) = (Deferred::default(), ClaimFirst::default());
            let mut held = Vec::new();
            match when {
                "waiting for a slot" => {
                    held = vec![
                        slot_now(&slots, GpuLane::Demand),
                        slot_now(&slots, GpuLane::Demand),
                    ];
                    let mut tile = sending(&channel, tile, &cancel, &Inline);
                    assert!(poll_once(tile.as_mut()).is_none());
                    assert_eq!(slots.waiters(GpuLane::Demand), 1);
                }
                "waiting to claim again" => {
                    a_prefetch_tile_in_flight(&slots);
                    first.0.asks(&slots, &clock);
                    let mut tile = sending(&channel, tile, &cancel, &first);
                    assert!(poll_once(tile.as_mut()).is_none());
                    held.push(first.0.granted().expect("the demand tile's slot"));
                    assert_eq!(slots.waiters(GpuLane::Prefetch), 1, "claims again");
                }
                _ => {
                    let mut tile = sending(&channel, tile, &cancel, &deferred);
                    assert!(poll_once(tile.as_mut()).is_none());
                    assert_eq!(slots.states(), ["demand", "free"], "held by the write");
                }
            }
            assert_eq!(slots.waiters(GpuLane::Demand), 0, "{when}");
            assert_eq!(slots.waiters(GpuLane::Prefetch), 0, "{when}");
            assert_eq!(channel.stats().depth(), 0, "{when}");
            assert_eq!(load.waiting(lane), 0, "{when}");
            deferred.run_all();
            drop(held);
            if when != "waiting to claim again" {
                assert_eq!(slots.states(), ["free", "free"], "{when}");
            }
        }

        // Sent and queued: the prefetch request waits in the channel with
        // its slot, which is free once its caller is gone, and the worker
        // can no longer start it.
        let clock = FakeClock::new();
        let (slots, _) = slots_with_targets();
        let (tx, mut rx) = mpsc::channel(2);
        let channel = slotted_channel(tx, &clock, &slots, GpuLane::Prefetch);
        let cancel = CancellationToken::new();
        let mut tile = sending(&channel, tile_for(12), &cancel, &Inline);
        assert!(poll_once(tile.as_mut()).is_none(), "sent and queued");
        assert_ne!(slots.states(), ["free", "free"], "the slot is sent");
        drop(tile);
        assert_eq!(
            slots.states(),
            ["free", "free"],
            "sent and queued: its slot"
        );
        assert_eq!(channel.stats().depth(), 0, "sent and queued");
        let request = rx.try_recv().expect("the request is still queued");
        assert!(!request.claim.start(), "the worker cannot start it");
    }

    /// How a request's caller reads the worker's reply: an encoded tile;
    /// cancelled before the worker started it (the caller leaves, and the
    /// worker can no longer start it), or waiting for it once started; a
    /// failed tile the CPU's to build again, or failed with the worker's
    /// shutdown; a handed-back image the CPU's; a reply never sent an
    /// error. Each counted once; the GPU's health untouched. A prefetch
    /// caller that leaves its queued request frees its slot at once.
    /// Catches: a cancel that leaves a started tile, a failed tile given
    /// magenta rather than built again (#531), a lost reply counted as a
    /// tile, a left request's slot held in the channel.
    #[test]
    fn a_reply_is_read_by_the_cancel_rule_and_counted_once() {
        let clock = FakeClock::new();
        for case in [
            "cancelled while queued",
            "cancelled once started",
            "failed",
            "failed at shutdown",
            "handed back",
            "dropped unanswered",
            "cancelled by the worker",
        ] {
            let (tx, mut rx) = mpsc::channel(2);
            let shutdown = CancellationToken::new();
            let health = SharedGpuHealth::new();
            let channel = GpuEncoderChannel::new(tx, health.clone(), shutdown.clone())
                .with_clock(clock.shared());
            let cancel = CancellationToken::new();
            let mut tile = sending(&channel, tile_for(12), &cancel, &Inline);
            assert!(poll_once(tile.as_mut()).is_none(), "{case}: sent");
            let request = rx.try_recv().expect("sent");
            let failure = || GpuEncodeReply::Processed {
                result: Err(DdsError::CompressionFailed("test: readback".to_string())),
                timing: GpuTileTiming::default(),
            };
            match case {
                "cancelled while queued" => {
                    cancel.cancel();
                    let end = poll_once(tile.as_mut()).expect("left at once");
                    assert!(matches!(end, Ok(Ok(TileEnd::Cancelled))), "{case}");
                    assert!(!request.claim.start(), "{case}: the worker cannot start it");
                }
                "cancelled once started" => {
                    assert!(request.claim.start());
                    cancel.cancel();
                    assert!(poll_once(tile.as_mut()).is_none(), "{case}: waits");
                    encode_reply(request);
                    let end = poll_once(tile.as_mut()).expect("answered");
                    assert!(matches!(end, Ok(Ok(TileEnd::Encoded(_)))), "{case}");
                }
                "failed" | "failed at shutdown" => {
                    if case == "failed at shutdown" {
                        shutdown.cancel();
                    }
                    request.answer_as_worker(|_, _| failure());
                    let end = poll_once(tile.as_mut()).expect("answered").unwrap();
                    if case == "failed" {
                        assert!(
                            matches!(&end, Ok(TileEnd::Rebuild { why })
                                if why == "Compression failed: test: readback"),
                            "{case}: {end:?}"
                        );
                    } else {
                        assert!(end.is_err(), "{case}: {end:?}");
                    }
                }
                "handed back" => {
                    request.answer_as_worker(|image, _| GpuEncodeReply::Returned {
                        image,
                        reason: "lost".to_string(),
                    });
                    let end = poll_once(tile.as_mut()).expect("answered").unwrap();
                    assert!(
                        matches!(&end, Ok(TileEnd::Cpu { image, why: CpuWhy::HandedBack(r) })
                            if image.width() == 12 && r == "lost"),
                        "{case}: {end:?}"
                    );
                }
                "dropped unanswered" => {
                    drop(request);
                    let end = poll_once(tile.as_mut()).expect("answered").unwrap();
                    assert_eq!(
                        end.unwrap_err().to_string(),
                        "Compression failed: GPU worker dropped response channel"
                    );
                }
                _ => {
                    request.answer_as_worker(|_, _| GpuEncodeReply::Cancelled);
                    let end = poll_once(tile.as_mut()).expect("answered");
                    assert!(matches!(end, Ok(Ok(TileEnd::Cancelled))), "{case}");
                }
            }
            let counted = sample(&channel);
            let (tiles, cancelled, fallback, failed) = match case {
                "cancelled while queued" | "cancelled by the worker" => (0, 1, 0, 0),
                "cancelled once started" => (1, 0, 0, 0),
                "failed" | "handed back" => (0, 0, 1, 0),
                _ => (0, 0, 0, 1),
            };
            assert_eq!(
                (
                    counted.tiles(),
                    counted.cancelled,
                    counted.fallback,
                    counted.failed
                ),
                (tiles, cancelled, fallback, failed),
                "{case}"
            );
            assert!(!health.is_failed(), "{case}");
            assert_eq!(channel.stats().depth(), 0, "{case}");
        }

        // Cancelled while queued with a slot: the caller leaves, its
        // prefetch slot is free at once rather than waiting in the channel
        // with the request, and the worker can no longer start it (#486).
        let (slots, _) = slots_with_targets();
        let (tx, mut rx) = mpsc::channel(2);
        let channel = slotted_channel(tx, &clock, &slots, GpuLane::Prefetch);
        let cancel = CancellationToken::new();
        let mut tile = sending(&channel, tile_for(12), &cancel, &Inline);
        assert!(poll_once(tile.as_mut()).is_none(), "sent with its slot");
        assert_ne!(slots.states(), ["free", "free"], "the slot is sent");
        cancel.cancel();
        let end = poll_once(tile.as_mut()).expect("left at once");
        assert!(matches!(end, Ok(Ok(TileEnd::Cancelled))), "{end:?}");
        assert_eq!(slots.states(), ["free", "free"], "its slot is free at once");
        let request = rx.try_recv().expect("the request is still queued");
        assert!(!request.claim.start(), "the worker cannot start it");
        assert_eq!(sample(&channel).cancelled, 1);
    }

    /// An unsupported format is refused before anything is sent or
    /// counted. Catches: a BC3 tile reaching the worker, or the depth.
    #[test]
    fn an_unsupported_format_is_refused_before_anything_is_sent() {
        let (tx, mut rx) = mpsc::channel(2);
        let channel = handle(tx);
        let tile = TileForGpu {
            format: DdsFormat::BC3,
            ..tile_for(4)
        };
        let out = poll_once(sending(&channel, tile, &CancellationToken::new(), &Inline).as_mut());
        assert!(matches!(out, Some(Ok(Err(DdsError::UnsupportedFormat(_))))));
        assert!(rx.try_recv().is_err());
        assert!(channel.stats().take_sample().is_none());
    }

    // -------------------------------------------------------------------------
    // Before the first tile: the start trial and the slots, `prepare` called
    // directly
    // -------------------------------------------------------------------------

    /// The worker's unit on `load`, with a trial of `runs` timed tiles of
    /// `tile`, or none.
    fn unit_on(load: &Arc<GpuUnitLoad>, trial: Option<(TrialTile, usize)>) -> UnitWorker {
        UnitWorker {
            load: Arc::clone(load),
            device: "GPU".to_string(),
            trial: trial.map(|(tile, runs)| StartTrial { tile, runs }),
        }
    }

    /// `prepare` on `processor` and `unit`, the shutdown and health given.
    fn prepared<P: PipelinedProcessor>(
        processor: &mut P,
        unit: &mut UnitWorker,
        shutdown: &CancellationToken,
        health: &SharedGpuHealth,
        clock: &FakeClock,
    ) -> Result<(), LoopEnd> {
        super::inner::prepare(processor, unit, shutdown, health, RULE, clock)
    }

    /// A trial that passes: each kernel's untimed tile then its timed ones,
    /// the faster kernel switched back to and kept, its median seeding `L`
    /// and `P`, the trial tile let go, and the unit ready only then.
    /// Catches: the warm-up counted, the faster kernel not switched back to,
    /// the figures not seeded, the 64 MiB tile kept for the session, a unit
    /// ready before its trial.
    #[test]
    fn a_passed_trial_keeps_the_faster_kernel_seeds_the_figures_and_lets_the_tile_go() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let tile = TrialTile::new(8);
        let mut unit = unit_on(&load, Some((tile.clone(), 1)));
        let mut processor = KernelClock {
            slow_first: true,
            ..KernelClock::new(&clock)
        };
        let health = SharedGpuHealth::new();
        assert!(!load.is_ready(), "starting before the trial");

        let prepared = prepared(
            &mut processor,
            &mut unit,
            &CancellationToken::new(),
            &health,
            &clock,
        );

        assert_eq!(prepared, Ok(()));
        let ms = Duration::from_millis;
        assert_eq!(
            (load.latency.get(), load.period.get()),
            (Some(ms(12)), Some(ms(12)))
        );
        let mut expected = vec![Bc1Kernel::BlockCompression; 2];
        expected.extend([Bc1Kernel::FitRefine; 2]);
        assert_eq!(*processor.ran.lock().unwrap(), expected);
        assert_eq!(
            processor.kernel,
            Bc1Kernel::BlockCompression,
            "the kernel kept"
        );
        assert!(unit.trial.is_none());
        assert_eq!(tile.holders(), 1, "the worker let go of the trial tile");
        assert!(load.is_ready());
        assert!(!health.is_failed());
    }

    /// A kernel that errors in time is left out and the other kept; a
    /// unit with no trial is ready at once, its figures unseeded.
    #[test]
    fn a_kernel_failing_in_time_is_left_out_and_no_trial_is_ready_at_once() {
        let clock = FakeClock::new();
        let load = Arc::new(GpuUnitLoad::new());
        let mut processor = KernelClock {
            fail_kernel: Some(Bc1Kernel::BlockCompression),
            ..KernelClock::new(&clock)
        };
        let mut unit = unit_on(&load, Some((TrialTile::new(8), 2)));
        let health = SharedGpuHealth::new();
        let shutdown = CancellationToken::new();
        let prepared_one = prepared(&mut processor, &mut unit, &shutdown, &health, &clock);
        assert_eq!(prepared_one, Ok(()));
        assert_eq!(load.latency.get(), Some(Duration::from_millis(30)));
        assert_eq!(processor.kernel, Bc1Kernel::FitRefine);
        assert!(!health.is_failed());

        let load = Arc::new(GpuUnitLoad::new());
        let mut unit = unit_on(&load, None);
        let mut processor = KernelClock::new(&clock);
        let prepared_none = prepared(&mut processor, &mut unit, &shutdown, &health, &clock);
        assert_eq!(prepared_none, Ok(()));
        assert!(load.is_ready());
        assert_eq!(load.latency.get(), None);
        assert!(processor.ran.lock().unwrap().is_empty());
    }

    /// A trial case: its name, the processor, the timed runs, the end
    /// expected and how the GPU's failure starts.
    type TrialCase<'a> = (
        &'a str,
        KernelClock,
        usize,
        Result<(), LoopEnd>,
        Option<&'a str>,
    );

    /// How a trial that does not pass ends the loop: failed in time, the
    /// GPU failed and the processor dropped; late (failing or not) or
    /// panicking, failed and the processor left undropped; nothing timed,
    /// failed; a shutdown, no failure. The unit is never ready. Catches:
    /// the lateness checked after the error, a hung GPU's processor
    /// dropped, a GPU serving without `L` and `P`, a shutdown that fails
    /// the GPU.
    #[test]
    fn a_trial_that_does_not_pass_ends_the_loop_by_how_it_failed() {
        let clock = FakeClock::new();
        let failed = |abandon| Err(LoopEnd::TrialFailed { abandon });
        let cases: [TrialCase; 6] = [
            (
                "failed in time",
                KernelClock {
                    fail: true,
                    ..KernelClock::new(&clock)
                },
                2,
                failed(false),
                Some("GPU start trial failed: "),
            ),
            (
                "late",
                KernelClock {
                    took: Some(LATE),
                    ..KernelClock::new(&clock)
                },
                1,
                failed(true),
                Some("GPU start trial failed: "),
            ),
            (
                "late and failed",
                KernelClock {
                    took: Some(LATE),
                    fail: true,
                    ..KernelClock::new(&clock)
                },
                1,
                failed(true),
                Some("GPU start trial failed: "),
            ),
            (
                "panicked",
                KernelClock {
                    panic: true,
                    ..KernelClock::new(&clock)
                },
                1,
                failed(true),
                Some("GPU start trial panicked: "),
            ),
            (
                "timed nothing",
                KernelClock::new(&clock),
                0,
                failed(false),
                Some("GPU start trial failed: "),
            ),
            (
                "shut down",
                KernelClock::new(&clock),
                2,
                Err(LoopEnd::ShutDown),
                None,
            ),
        ];
        for (case, mut processor, runs, expected, failure) in cases {
            let load = Arc::new(GpuUnitLoad::new());
            let mut unit = unit_on(&load, Some((TrialTile::new(8), runs)));
            let health = SharedGpuHealth::new();
            let shutdown = CancellationToken::new();
            if case == "shut down" {
                shutdown.cancel();
            }
            let prepared = prepared(&mut processor, &mut unit, &shutdown, &health, &clock);
            assert_eq!(prepared, expected, "{case}");
            match (failure, health.failure()) {
                (None, None) => {}
                (Some(start), Some(reason)) => {
                    assert!(reason.starts_with(start), "{case}: {reason}");
                    if case.starts_with("late") {
                        assert!(reason.contains("deadline"), "{case}: {reason}");
                    }
                    if case == "timed nothing" {
                        assert!(reason.contains("timed no tile"), "{case}: {reason}");
                    }
                }
                (want, got) => panic!("{case}: {want:?} {got:?}"),
            }
            assert!(!load.is_ready(), "{case}");
            assert_eq!(load.latency.get(), None, "{case}");
        }
    }

    /// Slots that cannot be made fail the GPU and drop the processor;
    /// publishing that panics fails it and leaves the processor undropped.
    /// Either way the unit is never ready. Catches: the abandon flags of
    /// the two endings swapped.
    #[test]
    fn slots_not_made_fail_the_gpu_and_a_panic_leaves_the_processor() {
        use crate::dds::gpu_upload::test_slots::Publishing;
        let clock = FakeClock::new();
        for (publishing, abandon, reason) in [
            (
                Publishing::Fails,
                false,
                "GPU upload slots could not be made",
            ),
            (Publishing::Panics, true, "GPU upload slots panicked"),
        ] {
            let load = Arc::new(GpuUnitLoad::new());
            let mut unit = unit_on(&load, None);
            let mut processor = SlottedProcessor::new().publishing(publishing);
            let health = SharedGpuHealth::new();
            let prepared = prepared(
                &mut processor,
                &mut unit,
                &CancellationToken::new(),
                &health,
                &clock,
            );
            assert_eq!(prepared, Err(LoopEnd::TrialFailed { abandon }), "{reason}");
            assert!(
                health.failure().is_some_and(|r| r.starts_with(reason)),
                "{reason}"
            );
            assert!(!load.is_ready(), "{reason}");
        }
    }

    /// The loop that ends before serving answers the queue: failed with a
    /// shutdown, handed back with the GPU's failure otherwise, each place
    /// released; the processor dropped or not as the trial's end says; a
    /// trial that passes serves the queue on the kernel kept, the unit
    /// starting until then. Catches: a queued tile left unanswered by a
    /// failed trial, a request taken or a unit ready before the trial ends.
    #[test]
    fn a_loop_that_ends_before_serving_answers_its_queue() {
        let clock = FakeClock::new();
        for case in ["passed", "failed", "panicked", "shut down"] {
            let load = Arc::new(GpuUnitLoad::new());
            let health = SharedGpuHealth::new();
            let shutdown = CancellationToken::new();
            if case == "shut down" {
                shutdown.cancel();
            }
            let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
            let reply = sent_reserved(&tx, &clock, 4, &load, GpuLane::Demand);
            drop(tx);
            let ready_at_each = Arc::default();
            let kernels = KernelClock {
                fail: case == "failed",
                panic: case == "panicked",
                ready_at_each: Some((Arc::clone(&load), Arc::clone(&ready_at_each))),
                ..KernelClock::new(&clock)
            };
            let ran = Arc::clone(&kernels.ran);
            let (processor, probe) = released(kernels);
            let end = super::inner::run_worker_loop(
                processor,
                WorkerQueues::from(rx),
                shutdown,
                health.clone(),
                RULE,
                clock.shared(),
                unit_on(&load, Some((TrialTile::new(8), 1))),
            );
            let reply = answer(reply);
            assert_eq!(
                load.waiting(GpuLane::Demand),
                0,
                "{case}: its place released"
            );
            match case {
                "passed" => {
                    assert_eq!(end, LoopEnd::Closed);
                    processed(reply).0.unwrap();
                    assert_eq!(
                        ran.lock().unwrap().last(),
                        Some(&Bc1Kernel::BlockCompression)
                    );
                    assert_eq!(
                        *ready_at_each.lock().unwrap(),
                        [false, false, false, false, true],
                        "starting through the trial's four tiles, the queued tile after"
                    );
                    assert!(probe.dropped());
                }
                "failed" | "panicked" => {
                    assert_eq!(
                        end,
                        LoopEnd::TrialFailed {
                            abandon: case == "panicked"
                        }
                    );
                    let (image, reason) = returned(reply);
                    assert_eq!(image.width(), 4);
                    assert!(reason.starts_with("GPU start trial"), "{reason}");
                    assert_eq!(probe.dropped(), case == "failed", "{case}");
                }
                _ => {
                    assert_eq!(end, LoopEnd::ShutDown);
                    let (result, _) = processed(reply);
                    assert_eq!(
                        error_text(&result),
                        "Compression failed: GPU worker shut down"
                    );
                    assert!(!health.is_failed());
                }
            }
        }
    }
}
