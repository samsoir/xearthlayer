//! Per-sample figures of the GPU encode path (#419): the stages of each
//! tile, and how many tiles are on their way through the channel, each
//! counted from its first wait on its GPU to its end: a prefetch tile's
//! wait for its turn to be assembled (#532), a demand tile's first ask for
//! an upload slot.
//!
//! [`GpuEncoderChannel`](super::gpu_channel::GpuEncoderChannel) records
//! every request it is given, in stats of its own, so each lane's channel
//! (#421) has its own queue depth and queue wait: the stages of each
//! encoded tile, a count of the requests that came back without one, and a
//! count of the images the GPU did not take, which the encoder's fallback
//! encodes on the CPU (#420). In the service, a task started by
//! `service::builder::create_encoder` for each lane closes the window every
//! `metrics::MEMORY_SAMPLE_INTERVAL` (the memory sample's cadence) and logs
//! one `GPU encode sample` line, with the lane. Anything else holding a
//! channel must call [`GpuEncodeStats::take_sample`] itself; until it does,
//! each window keeps at most [`WINDOW_CAP`] tiles. The numbers go to the
//! log and, as spans, to the profile trace only: no metric events,
//! telemetry or dashboard.
//!
//! With upload slots (#486) a tile's queue stage runs from its slot claim
//! (`SlotClaim::asked_at`), so it includes the wait for a slot and the
//! caller's own write of level 0, and the copy into the upload buffer no
//! longer shows as `upload`. A prefetch tile written ahead whose slot went
//! to a demand tile is counted `yielded` on the prefetch lane: it claims
//! again and is a tile when the GPU has encoded it.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use super::gpu_channel::GpuTileTiming;
use super::gpu_health::SharedGpuHealth;
use super::lane::GpuLane;
use crate::metrics::{LatencySummary, LatencyWindow, MEMORY_SAMPLE_INTERVAL};

/// Tiles one window summarises at most. Past it a tile is only counted
/// ([`GpuSample::unsampled`]), so a channel nobody samples stays bounded.
/// A 60 s sample at 50 tiles/s holds 3,000.
pub const WINDOW_CAP: usize = 10_000;

/// The stage windows of one sample, each in microseconds.
#[derive(Default)]
struct StageWindows {
    /// Tiles in the windows below, at most [`WINDOW_CAP`].
    recorded: usize,
    /// Encoded tiles past the cap.
    unsampled: u64,
    /// Encoded tiles begun while another was in flight (#425), past the cap
    /// too.
    overlapped: u64,
    queue_wait: LatencyWindow,
    upload: LatencyWindow,
    gpu: LatencyWindow,
    /// Only the tiles that carried a mip time (#424).
    gpu_mips: LatencyWindow,
    /// Only the tiles that carried a kernel time (#476).
    gpu_kernel: LatencyWindow,
    readback: LatencyWindow,
    process: LatencyWindow,
    total: LatencyWindow,
}

/// One closed sample. Stage summaries cover the tiles encoded in it (the
/// first [`WINDOW_CAP`]); a request that came back without a tile counts in
/// [`failed`](Self::failed) only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuSample {
    pub queue_wait: Option<LatencySummary>,
    pub upload: Option<LatencySummary>,
    pub gpu: Option<LatencySummary>,
    /// The GPU's own time for each tile's mip chain, from timestamp queries
    /// (#424): as [`gpu_kernel`](Self::gpu_kernel), and also without the
    /// tiles of one level, which build no level.
    pub gpu_mips: Option<LatencySummary>,
    /// The GPU's own time for each tile's BC1 kernel, from timestamp
    /// queries (#476): `None` when no tile of the sample had one, as on a
    /// device without timestamp queries. Its count can be below the
    /// tiles' when some tiles' timestamps could not be read.
    pub gpu_kernel: Option<LatencySummary>,
    pub readback: Option<LatencySummary>,
    /// The worker's whole time per tile, from taking it to its finish
    /// (`GpuTileTiming::process`): under overlap (#425), latency that
    /// includes the tiles around it, not cost.
    pub process: Option<LatencySummary>,
    /// The caller's round trip, from the tile's first ask for an upload
    /// slot to the reply: its waits for a slot, its write of level 0, and
    /// any wait to claim a slot again after yielding one included.
    pub total: Option<LatencySummary>,
    /// Encoded tiles past [`WINDOW_CAP`], in no summary.
    pub unsampled: u64,
    /// Encoded tiles the worker began while another tile was in flight
    /// (#425): of [`tiles`](Self::tiles), how many overlapped the one
    /// before. Zero on the prefetch lane alone, which never has two in
    /// flight.
    pub overlapped: u64,
    /// Requests that ended in an error: a tile failed with the worker's
    /// shutdown (#464), a reply dropped unanswered, or a caller's write that
    /// could not run.
    pub failed: u64,
    /// Tiles the CPU encoded or built again instead (#420). The GPU did not
    /// take them: it had failed, its worker was not running, the worker
    /// handed its queue back, an upload slot was refused or could not be
    /// written, or a demand tile waited past the deadline
    /// (`HangRule::waited_out`), for an upload slot, in the queue or behind
    /// a late tile (#529). Or its GPU failed while a prefetch tile waited
    /// its turn to be assembled (#532): no image was made, and the tile is
    /// built on the CPU from its chunks. Or the GPU took the tile and lost
    /// it: a tile it failed, or held when found stuck, built again from its
    /// chunks (#531). Counted only when the CPU encode
    /// follows: a job cancelled by then is `cancelled`. Neither tiles nor
    /// failures.
    pub fallback: u64,
    /// Prefetch tiles written ahead whose upload slot went to a demand tile
    /// before the worker began them (#486): each claims a slot again and is
    /// encoded on the GPU after all, so it is neither a tile yet, nor a
    /// fallback, nor a failure. One tile yielded twice counts twice.
    pub yielded: u64,
    /// Demand tiles routed to this GPU that the check before the send moved
    /// to the CPU, because it was by then expected to finish first (#475).
    pub rerouted: u64,
    /// Tiles whose job was cancelled before the worker started them (#422):
    /// while they waited their turn to be assembled (#532), for an upload
    /// slot or to claim one again, the caller left its queued request, the
    /// worker skipped it, or its image came back to a job already
    /// cancelled, which encodes it on neither the GPU nor the CPU. Not
    /// encoded, and neither tiles, failures nor fallbacks.
    pub cancelled: u64,
    /// Tiles on their way through the channel when the sample closed (see
    /// [`GpuEncodeStats::depth`]): the backlog.
    pub depth_now: usize,
    /// The most tiles on their way at once during the sample.
    pub depth_max: usize,
}

impl GpuSample {
    /// Tiles encoded in the sample.
    pub fn tiles(&self) -> u64 {
        self.total.map_or(0, |s| s.count as u64) + self.unsampled
    }

    /// What the sample line says of the kernel time (#476): `timestamps`
    /// when tiles carried one, `no tiles` when nothing was encoded, and
    /// `unavailable` when tiles were encoded and none carried one, for any
    /// of these causes:
    ///
    /// - the device has no timestamp queries
    ///   (`wgpu::Features::TIMESTAMP_QUERY` not offered by the adapter);
    /// - the queue's timestamp period is not a positive finite number, so
    ///   no timer is built (`KernelTimer::new`);
    /// - the timer was dropped after its readback did not map
    ///   (`TimerError::Unmapped`), and no tile since failed, which would
    ///   have made the resources, and a timer, again;
    /// - every tile's ticks were unusable (`TimerError::Unusable`: a zero
    ///   tick, an end before its begin, or no time at all).
    ///
    /// The last two can also leave only some tiles timed:
    /// `gpu_kernel_tiles` on the sample line counts the tiles that were.
    pub fn kernel_timing(&self) -> &'static str {
        match (self.gpu_kernel, self.tiles()) {
            (Some(_), _) => "timestamps",
            (None, 0) => "no tiles",
            (None, _) => "unavailable",
        }
    }

    /// Nothing was encoded, failed or waiting during the sample.
    fn is_idle(&self) -> bool {
        self.tiles() == 0
            && self.failed == 0
            && self.fallback == 0
            && self.yielded == 0
            && self.rerouted == 0
            && self.cancelled == 0
            && self.depth_max == 0
            && self.depth_now == 0
    }
}

/// The GPU path's stage windows and queue depth, shared by every caller of
/// one channel.
#[derive(Default)]
pub struct GpuEncodeStats {
    window: Mutex<StageWindows>,
    failed: AtomicU64,
    fallback: AtomicU64,
    yielded: AtomicU64,
    rerouted: AtomicU64,
    device: std::sync::OnceLock<String>,
    cancelled: AtomicU64,
    depth: AtomicUsize,
    depth_peak: AtomicUsize,
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

impl GpuEncodeStats {
    /// Records one encoded tile: its stages and the caller's round trip.
    pub fn record_encoded(&self, timing: &GpuTileTiming, total: Duration) {
        let Ok(mut w) = self.window.lock() else {
            return;
        };
        w.overlapped += u64::from(timing.overlapped);
        if w.recorded >= WINDOW_CAP {
            w.unsampled += 1;
            return;
        }
        w.recorded += 1;
        w.queue_wait.record(micros(timing.queue_wait));
        w.upload.record(micros(timing.upload));
        w.gpu.record(micros(timing.gpu));
        if let Some(mips) = timing.gpu_mips {
            w.gpu_mips.record(micros(mips));
        }
        if let Some(kernel) = timing.gpu_kernel {
            w.gpu_kernel.record(micros(kernel));
        }
        w.readback.record(micros(timing.readback));
        w.process.record(micros(timing.process));
        w.total.record(micros(total));
    }

    /// Records one request that came back without a tile.
    pub fn record_failed(&self) {
        self.failed.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one image the GPU did not take, handed back to the caller.
    pub fn record_fallback(&self) {
        self.fallback.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one tile that gave its upload slot to a demand tile and
    /// claims again (#486).
    pub fn record_yielded(&self) {
        self.yielded.fetch_add(1, Ordering::Relaxed);
    }

    /// Records one tile the check before the send moved to the CPU (#475).
    pub fn record_rerouted(&self) {
        self.rerouted.fetch_add(1, Ordering::Relaxed);
    }

    /// Names the GPU on the sample line (#475); the first name is kept.
    pub fn name_device(&self, device: &str) {
        let _ = self.device.set(device.to_string());
    }

    /// Records one request whose job was cancelled before its tile started
    /// (#422).
    pub fn record_cancelled(&self) {
        self.cancelled.fetch_add(1, Ordering::Relaxed);
    }

    /// Tiles on their way through the channel now: prefetch tiles waiting
    /// their turn to be assembled (#532) and being assembled, and tiles of
    /// either lane waiting for an upload slot, being written, queued, in
    /// progress, and waiting to claim a slot again after yielding one
    /// (and, for a request without an upload slot, waiting in its send for
    /// room). The backlog: the channel's own
    /// `max_capacity() - capacity()` sees only the queued ones, which never
    /// pass the slot count, and the tiles holding a place to be assembled
    /// never pass `PREFETCH_ASSEMBLY_AHEAD`.
    ///
    /// It counts callers, not requests: a caller that leaves on a cancel
    /// (#422) stops counting at once, though its request may still be
    /// queued until the worker takes and drops it. So it can read lower
    /// than the channel's own count while cancelled requests wait to be
    /// taken.
    pub fn depth(&self) -> usize {
        self.depth.load(Ordering::Relaxed)
    }

    /// Counts one tile into the channel until the guard drops: raised when
    /// the tile first waits for anything on its GPU (a prefetch tile's turn
    /// to be assembled, `GpuEncoderChannel::wait_to_assemble`; else its
    /// first ask for a slot, `GpuEncoderChannel::send_tile`), lowered when
    /// the tile ends, however it ends. The guard owns its share of the
    /// stats, so the wait can hand it to the send.
    pub fn enter(self: &Arc<Self>) -> DepthGuard {
        let now = self.depth.fetch_add(1, Ordering::Relaxed) + 1;
        self.depth_peak.fetch_max(now, Ordering::Relaxed);
        DepthGuard(Arc::clone(self))
    }

    /// Closes the sample: its figures, and a new sample started. `None`
    /// when nothing was encoded, failed or waiting in it.
    pub fn take_sample(&self) -> Option<GpuSample> {
        let depth_now = self.depth();
        // The next sample's peak starts from what is in the channel now.
        let depth_max = self.depth_peak.swap(depth_now, Ordering::Relaxed);
        let failed = self.failed.swap(0, Ordering::Relaxed);
        let fallback = self.fallback.swap(0, Ordering::Relaxed);
        let yielded = self.yielded.swap(0, Ordering::Relaxed);
        let rerouted = self.rerouted.swap(0, Ordering::Relaxed);
        let cancelled = self.cancelled.swap(0, Ordering::Relaxed);
        let mut w = self.window.lock().ok()?;
        w.recorded = 0;
        let sample = GpuSample {
            queue_wait: w.queue_wait.take(),
            upload: w.upload.take(),
            gpu: w.gpu.take(),
            gpu_mips: w.gpu_mips.take(),
            gpu_kernel: w.gpu_kernel.take(),
            readback: w.readback.take(),
            process: w.process.take(),
            total: w.total.take(),
            unsampled: std::mem::take(&mut w.unsampled),
            overlapped: std::mem::take(&mut w.overlapped),
            failed,
            fallback,
            yielded,
            rerouted,
            cancelled,
            depth_now,
            depth_max: depth_max.max(depth_now),
        };
        (!sample.is_idle()).then_some(sample)
    }

    /// Logs the sample as `GPU encode sample`, with the channel's `lane`
    /// and the GPU's `health`, unless it was idle.
    pub fn log_sample(&self, lane: GpuLane, health: &SharedGpuHealth) {
        let Some(s) = self.take_sample() else {
            return;
        };
        // Milliseconds to two decimals: the small stages are under 1 ms.
        let ms = |us: u64| (us as f64 / 10.0).round() / 100.0;
        let fig = |s: Option<LatencySummary>| {
            s.map_or((0.0, 0.0, 0.0), |s| {
                (ms(s.median_us), ms(s.p95_us), ms(s.max_us))
            })
        };
        let (total_p50_ms, total_p95_ms, total_max_ms) = fig(s.total);
        let (queue_wait_p50_ms, queue_wait_p95_ms, queue_wait_max_ms) = fig(s.queue_wait);
        let (upload_p50_ms, upload_p95_ms, upload_max_ms) = fig(s.upload);
        let (gpu_p50_ms, gpu_p95_ms, gpu_max_ms) = fig(s.gpu);
        // Zero, with `gpu_kernel` saying why, when no tile had one.
        let (gpu_mips_p50_ms, gpu_mips_p95_ms, gpu_mips_max_ms) = fig(s.gpu_mips);
        let (gpu_kernel_p50_ms, gpu_kernel_p95_ms, gpu_kernel_max_ms) = fig(s.gpu_kernel);
        // The tiles that carried a kernel time, of `tiles`.
        let gpu_kernel_tiles = s.gpu_kernel.map_or(0, |k| k.count as u64);
        let (readback_p50_ms, readback_p95_ms, readback_max_ms) = fig(s.readback);
        let (process_p50_ms, process_p95_ms, process_max_ms) = fig(s.process);
        tracing::info!(
            device = self.device.get().map_or("GPU", String::as_str),
            lane = lane.name(),
            tiles = s.tiles(),
            unsampled = s.unsampled,
            overlapped = s.overlapped,
            failed = s.failed,
            fallback = s.fallback,
            yielded = s.yielded,
            rerouted = s.rerouted,
            cancelled = s.cancelled,
            health = if health.is_failed() {
                "failed"
            } else {
                "healthy"
            },
            depth_now = s.depth_now,
            depth_max = s.depth_max,
            total_p50_ms,
            total_p95_ms,
            total_max_ms,
            queue_wait_p50_ms,
            queue_wait_p95_ms,
            queue_wait_max_ms,
            upload_p50_ms,
            upload_p95_ms,
            upload_max_ms,
            gpu_p50_ms,
            gpu_p95_ms,
            gpu_max_ms,
            gpu_kernel = s.kernel_timing(),
            gpu_kernel_tiles,
            gpu_mips_p50_ms,
            gpu_mips_p95_ms,
            gpu_mips_max_ms,
            gpu_kernel_p50_ms,
            gpu_kernel_p95_ms,
            gpu_kernel_max_ms,
            readback_p50_ms,
            readback_p95_ms,
            readback_max_ms,
            process_p50_ms,
            process_p95_ms,
            process_max_ms,
            "GPU encode sample"
        );
    }
}

/// One tile counted in [`GpuEncodeStats::depth`] while it lives, from its
/// first wait on its GPU to its end.
pub struct DepthGuard(Arc<GpuEncodeStats>);

impl std::fmt::Debug for DepthGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DepthGuard")
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        self.0.depth.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Logs a sample of `lane`'s `stats`, with `health`, every
/// [`MEMORY_SAMPLE_INTERVAL`] until `shutdown` is cancelled or the stats are
/// dropped with their channel. Must be called inside a Tokio runtime.
pub(crate) fn start_sample_log(
    lane: GpuLane,
    stats: Weak<GpuEncodeStats>,
    health: SharedGpuHealth,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    sample_log_every(MEMORY_SAMPLE_INTERVAL, lane, stats, health, shutdown)
}

fn sample_log_every(
    period: Duration,
    lane: GpuLane,
    stats: Weak<GpuEncodeStats>,
    health: SharedGpuHealth,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tick.tick() => {}
            }
            match next_sample(&stats, &shutdown) {
                SampleStep::Stop => break,
                SampleStep::Log(stats) => stats.log_sample(lane, &health),
            }
        }
    })
}

/// What the sample log does at a tick.
enum SampleStep {
    /// End: the shutdown is cancelled, or the stats were dropped with their
    /// channel.
    Stop,
    /// Log a sample of these stats.
    Log(Arc<GpuEncodeStats>),
}

/// The sample log's step at a tick: it stops once `shutdown` is cancelled
/// or `stats` are gone, and otherwise logs a sample of them.
fn next_sample(stats: &Weak<GpuEncodeStats>, shutdown: &CancellationToken) -> SampleStep {
    if shutdown.is_cancelled() {
        return SampleStep::Stop;
    }
    match stats.upgrade() {
        Some(stats) => SampleStep::Log(stats),
        None => SampleStep::Stop,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn timing(scale: u64) -> GpuTileTiming {
        GpuTileTiming {
            queue_wait: ms(scale),
            upload: ms(3 * scale),
            gpu: ms(4 * scale),
            gpu_mips: Some(Duration::from_micros(1_500 * scale)),
            gpu_kernel: Some(Duration::from_micros(2_500 * scale)),
            readback: ms(5 * scale),
            process: ms(14 * scale),
            overlapped: false,
        }
    }

    /// A tile from a device without timestamp queries.
    fn untimed(scale: u64) -> GpuTileTiming {
        GpuTileTiming {
            gpu_mips: None,
            gpu_kernel: None,
            ..timing(scale)
        }
    }

    #[test]
    fn an_idle_sample_is_none() {
        assert!(GpuEncodeStats::default().take_sample().is_none());
    }

    #[test]
    fn a_sample_summarises_each_stage_and_counts_failures_apart() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&timing(1), ms(16));
        stats.record_encoded(&timing(2), ms(31));
        stats.record_failed();

        let s = stats.take_sample().expect("a busy sample");
        assert_eq!(s.tiles(), 2);
        assert_eq!(s.failed, 1);
        let max = |s: Option<LatencySummary>| s.map(|s| (s.max_us, s.count));
        assert_eq!(max(s.queue_wait), Some((2_000, 2)));
        assert_eq!(max(s.upload), Some((6_000, 2)));
        assert_eq!(max(s.gpu), Some((8_000, 2)));
        assert_eq!(max(s.gpu_mips), Some((3_000, 2)));
        assert_eq!(max(s.gpu_kernel), Some((5_000, 2)));
        assert_eq!(max(s.readback), Some((10_000, 2)));
        assert_eq!(max(s.process), Some((28_000, 2)));
        assert_eq!(max(s.total), Some((31_000, 2)));
        assert_eq!(s.total.unwrap().median_us, 16_000);
        assert_eq!(s.overlapped, 0);

        assert!(stats.take_sample().is_none(), "taking starts a new sample");
    }

    /// A channel nobody samples stays bounded: past the cap a tile is only
    /// counted, and the next window starts empty.
    #[test]
    fn a_window_summarises_at_most_its_cap_and_counts_the_rest() {
        let stats = GpuEncodeStats::default();
        for _ in 0..WINDOW_CAP + 3 {
            stats.record_encoded(&timing(1), ms(16));
        }
        let s = stats.take_sample().expect("a busy sample");
        assert_eq!(s.total.unwrap().count, WINDOW_CAP);
        assert_eq!(s.unsampled, 3);
        assert_eq!(s.tiles(), WINDOW_CAP as u64 + 3);

        stats.record_encoded(&timing(1), ms(16));
        let s = stats.take_sample().expect("a busy sample");
        assert_eq!((s.total.unwrap().count, s.unsampled), (1, 0));
    }

    /// Tiles begun while another was in flight (#425) are counted, past the
    /// cap too, and the count starts again with the next sample.
    #[test]
    fn the_tiles_begun_behind_another_are_counted() {
        let stats = GpuEncodeStats::default();
        let behind = GpuTileTiming {
            overlapped: true,
            ..timing(1)
        };
        stats.record_encoded(&timing(1), ms(16));
        stats.record_encoded(&behind, ms(16));
        stats.record_encoded(&behind, ms(16));
        let s = stats.take_sample().expect("a busy sample");
        assert_eq!((s.tiles(), s.overlapped), (3, 2));

        for _ in 0..WINDOW_CAP {
            stats.record_encoded(&timing(1), ms(16));
        }
        stats.record_encoded(&behind, ms(16));
        let s = stats.take_sample().expect("a busy sample");
        assert_eq!((s.unsampled, s.overlapped), (1, 1));
    }

    /// The kernel window holds only the tiles that carried a kernel time:
    /// a tile whose timestamps could not be read leaves it, not a zero.
    #[test]
    fn the_kernel_time_is_summarised_over_the_tiles_that_have_one() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&timing(1), ms(16));
        stats.record_encoded(&untimed(2), ms(31));
        stats.record_encoded(&timing(3), ms(40));

        let s = stats.take_sample().expect("a busy sample");
        assert_eq!(s.tiles(), 3);
        let kernel = s.gpu_kernel.expect("two tiles had a kernel time");
        assert_eq!((kernel.count, kernel.max_us), (2, 7_500));
        assert_eq!(s.kernel_timing(), "timestamps");
    }

    /// A tile of one level builds no level on the GPU (#424): it has a
    /// kernel time and no mip time, and the mip window holds the others.
    #[test]
    fn the_mip_time_is_summarised_over_the_tiles_that_built_a_level() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&timing(1), ms(16));
        stats.record_encoded(
            &GpuTileTiming {
                gpu_mips: None,
                ..timing(2)
            },
            ms(31),
        );

        let s = stats.take_sample().expect("a busy sample");
        let mips = s.gpu_mips.expect("one tile built levels");
        assert_eq!((mips.count, mips.max_us), (1, 1_500));
        assert_eq!(s.gpu_kernel.map(|k| k.count), Some(2));
    }

    #[test]
    fn a_device_without_timestamps_has_no_kernel_summary() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&untimed(1), ms(16));
        let s = stats.take_sample().expect("a busy sample");
        assert_eq!(s.gpu_kernel, None);
        assert_eq!(s.kernel_timing(), "unavailable");
    }

    #[test]
    fn a_sample_without_tiles_says_so_of_the_kernel_time() {
        let stats = GpuEncodeStats::default();
        stats.record_failed();
        let s = stats.take_sample().expect("a failure is not idle");
        assert_eq!(s.kernel_timing(), "no tiles");
    }

    #[test]
    fn handed_back_images_are_counted_apart_from_tiles_and_failures() {
        let stats = GpuEncodeStats::default();
        stats.record_fallback();
        stats.record_fallback();
        let s = stats.take_sample().expect("a fallback is not idle");
        assert_eq!((s.tiles(), s.failed, s.fallback), (0, 0, 2));
        assert!(stats.take_sample().is_none(), "taking starts a new sample");
    }

    #[test]
    fn rerouted_tiles_are_counted_and_make_a_sample_not_idle() {
        let stats = GpuEncodeStats::default();
        stats.record_rerouted();
        let sample = stats.take_sample().expect("not idle");
        assert_eq!(sample.rerouted, 1);
        assert!(stats.take_sample().is_none());
    }

    #[test]
    fn the_sample_line_names_its_device_and_its_rerouted_tiles() {
        let stats = GpuEncodeStats::default();
        stats.name_device("Radeon 890M");
        stats.record_rerouted();
        let events = capture_events(|| stats.log_sample(GpuLane::Demand, &SharedGpuHealth::new()));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        assert_eq!(
            line.get("device").map(String::as_str),
            Some("\"Radeon 890M\"")
        );
        assert_eq!(line.get("rerouted").map(String::as_str), Some("1"));
    }

    /// Catches: a window in which tiles only yielded their slots logged
    /// nothing, and a yield counted as a fallback or a failure.
    #[test]
    fn yielded_tiles_are_counted_apart_and_make_a_sample_not_idle() {
        let stats = GpuEncodeStats::default();
        stats.record_yielded();
        stats.record_yielded();
        let s = stats.take_sample().expect("a yield is not idle");
        assert_eq!((s.tiles(), s.failed, s.fallback, s.yielded), (0, 0, 0, 2));
        assert!(stats.take_sample().is_none());
        stats.record_yielded();
        let events =
            capture_events(|| stats.log_sample(GpuLane::Prefetch, &SharedGpuHealth::new()));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        assert_eq!(line.get("yielded").map(String::as_str), Some("1"));
    }

    #[test]
    fn a_sample_of_failures_only_is_not_idle() {
        let stats = GpuEncodeStats::default();
        stats.record_failed();
        let s = stats.take_sample().expect("a failure is not idle");
        assert_eq!((s.tiles(), s.failed), (0, 1));
    }

    #[test]
    fn depth_rises_with_each_request_and_falls_as_each_is_answered() {
        let stats = Arc::new(GpuEncodeStats::default());
        let a = stats.enter();
        let b = stats.enter();
        let c = stats.enter();
        assert_eq!(stats.depth(), 3);
        drop(b);
        assert_eq!(stats.depth(), 2);

        let s = stats.take_sample().expect("requests are waiting");
        assert_eq!((s.depth_now, s.depth_max), (2, 3));
        drop((a, c));
        assert_eq!(stats.depth(), 0);

        // The next sample's peak starts from the depth at the last close.
        let s = stats.take_sample().expect("two were in the channel");
        assert_eq!((s.depth_now, s.depth_max), (0, 2));
        assert!(stats.take_sample().is_none());
    }

    /// Every field of every event emitted while `f` runs.
    fn capture_events(f: impl FnOnce()) -> Vec<HashMap<String, String>> {
        use tracing_subscriber::layer::SubscriberExt;

        struct Visitor<'a>(&'a mut HashMap<String, String>);
        impl tracing::field::Visit for Visitor<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.insert(field.name().to_string(), format!("{v:?}"));
            }
        }
        struct Layer(Arc<Mutex<Vec<HashMap<String, String>>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let mut fields = HashMap::new();
                event.record(&mut Visitor(&mut fields));
                self.0.lock().unwrap().push(fields);
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Layer(Arc::clone(&events)));
        tracing::subscriber::with_default(subscriber, f);
        let captured = events.lock().unwrap().clone();
        captured
    }

    #[test]
    fn the_sample_line_carries_every_stage_in_milliseconds() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&timing(1), Duration::from_micros(16_234));

        let events =
            capture_events(|| stats.log_sample(GpuLane::Prefetch, &SharedGpuHealth::new()));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        for (field, value) in [
            ("lane", "\"prefetch\""),
            ("tiles", "1"),
            ("unsampled", "0"),
            ("overlapped", "0"),
            ("failed", "0"),
            ("fallback", "0"),
            ("yielded", "0"),
            ("cancelled", "0"),
            ("health", "\"healthy\""),
            ("depth_now", "0"),
            ("depth_max", "0"),
            ("total_max_ms", "16.23"),
            ("queue_wait_p50_ms", "1.0"),
            ("upload_max_ms", "3.0"),
            ("gpu_p50_ms", "4.0"),
            ("gpu_kernel", "\"timestamps\""),
            ("gpu_kernel_tiles", "1"),
            ("gpu_kernel_p50_ms", "2.5"),
            ("gpu_kernel_max_ms", "2.5"),
            ("gpu_mips_p50_ms", "1.5"),
            ("gpu_mips_max_ms", "1.5"),
            ("readback_p50_ms", "5.0"),
            ("process_p50_ms", "14.0"),
        ] {
            assert_eq!(line.get(field).map(String::as_str), Some(value), "{field}");
        }
    }

    /// On a device without timestamp queries the line says the kernel time
    /// is unavailable, its figures zero (#476).
    #[test]
    fn the_sample_line_says_when_the_kernel_time_is_unavailable() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&untimed(1), ms(16));

        let events = capture_events(|| stats.log_sample(GpuLane::Demand, &SharedGpuHealth::new()));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        for (field, value) in [
            ("gpu_kernel", "\"unavailable\""),
            ("gpu_kernel_tiles", "0"),
            ("gpu_kernel_p50_ms", "0.0"),
            ("gpu_mips_p50_ms", "0.0"),
            ("gpu_p50_ms", "4.0"),
        ] {
            assert_eq!(line.get(field).map(String::as_str), Some(value), "{field}");
        }
    }

    /// When only some tiles carried a kernel time, the line counts them
    /// beside the tiles, so the percentiles are read against the tiles
    /// they cover (#476).
    #[test]
    fn the_sample_line_counts_the_tiles_that_carried_a_kernel_time() {
        let stats = GpuEncodeStats::default();
        stats.record_encoded(&timing(1), ms(16));
        stats.record_encoded(&untimed(2), ms(31));
        stats.record_encoded(&timing(3), ms(40));

        let events = capture_events(|| stats.log_sample(GpuLane::Demand, &SharedGpuHealth::new()));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        for (field, value) in [
            ("tiles", "3"),
            ("gpu_kernel", "\"timestamps\""),
            ("gpu_kernel_tiles", "2"),
            ("gpu_kernel_max_ms", "7.5"),
        ] {
            assert_eq!(line.get(field).map(String::as_str), Some(value), "{field}");
        }
    }

    /// After the GPU failed, the line shows it and counts the images the
    /// fallback encoded (#420).
    #[test]
    fn the_sample_line_shows_a_failed_gpu_and_its_fallback_encodes() {
        let stats = GpuEncodeStats::default();
        stats.record_fallback();
        let health = SharedGpuHealth::new();
        health.fail("GPU worker panicked: test");

        let events = capture_events(|| stats.log_sample(GpuLane::Demand, &health));
        let line = events
            .iter()
            .find(|e| e.get("message").map(String::as_str) == Some("GPU encode sample"))
            .expect("a sample line");
        for (field, value) in [("tiles", "0"), ("fallback", "1"), ("health", "\"failed\"")] {
            assert_eq!(line.get(field).map(String::as_str), Some(value), "{field}");
        }
        // The full-channel policy is gone, and its count with it.
        assert!(!line.contains_key("busy"));
    }

    #[test]
    fn an_idle_sample_logs_nothing() {
        let stats = GpuEncodeStats::default();
        assert!(
            capture_events(|| stats.log_sample(GpuLane::Demand, &SharedGpuHealth::new()))
                .is_empty()
        );
    }

    /// A cancelled shutdown stops the sample log at its tick, live stats
    /// or not. Catches: the shutdown read after the stats, or not at all.
    #[test]
    fn a_cancelled_shutdown_stops_the_sample_log() {
        let stats = Arc::new(GpuEncodeStats::default());
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        assert!(matches!(
            next_sample(&Arc::downgrade(&stats), &shutdown),
            SampleStep::Stop
        ));
    }

    /// Stats dropped with their channel stop the sample log at its next
    /// tick. Catches: a log that outlives its channel.
    #[test]
    fn dropped_stats_stop_the_sample_log() {
        let stats = Arc::new(GpuEncodeStats::default());
        let weak = Arc::downgrade(&stats);
        drop(stats);
        assert!(matches!(
            next_sample(&weak, &CancellationToken::new()),
            SampleStep::Stop
        ));
    }

    /// While its stats live and the shutdown is not cancelled, each tick
    /// logs a sample of those stats. Catches: a log that stops early, or
    /// samples anything but its own lane's stats.
    #[test]
    fn live_stats_are_logged() {
        let stats = Arc::new(GpuEncodeStats::default());
        let step = next_sample(&Arc::downgrade(&stats), &CancellationToken::new());
        let SampleStep::Log(logged) = step else {
            panic!("live stats are logged");
        };
        assert!(Arc::ptr_eq(&logged, &stats));
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_sample_log_ends_at_shutdown() {
        let stats = Arc::new(GpuEncodeStats::default());
        let shutdown = CancellationToken::new();
        let task = start_sample_log(
            GpuLane::Demand,
            Arc::downgrade(&stats),
            SharedGpuHealth::new(),
            shutdown.clone(),
        );
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the task ends at once")
            .unwrap();
    }

    #[tokio::test]
    #[cfg_attr(
        not(feature = "system-tests"),
        ignore = "system test: make test-system"
    )]
    async fn the_sample_log_ends_at_the_tick_after_its_stats_are_dropped() {
        let stats = Arc::new(GpuEncodeStats::default());
        let period = Duration::from_millis(10);
        let task = sample_log_every(
            period,
            GpuLane::Demand,
            Arc::downgrade(&stats),
            SharedGpuHealth::new(),
            CancellationToken::new(),
        );
        tokio::time::sleep(period * 3).await;
        assert!(!task.is_finished(), "the task ticks while its stats live");
        drop(stats);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("the task ends at its next tick")
            .unwrap();
    }
}
