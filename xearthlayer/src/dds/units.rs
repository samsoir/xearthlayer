//! The session's compute units (#475): the registry.
//!
//! [`ComputeUnits`] holds the GPU units XEarthLayer was given, in
//! `gpu.devices` order (each a [`GpuUnit`]: its adapter, its channels, its
//! load), the scheduler made over them, and the name the dashboard shows
//! for each. Three jobs, each stated once:
//!
//! - **deciding** is the scheduler's (`dds::compute`), which knows of each
//!   GPU only its health and its load ([`ScheduledGpu`]) and nothing of
//!   channels: this registry makes it from its units, so GPU `n` of the
//!   scheduler is unit `n` here by construction;
//! - **who the units are and how a tile reaches one** is this registry's:
//!   [`ComputeUnits::gpus`], and for a tile the scheduler routed to a GPU
//!   ([`GpuTicket`]) its channel ([`ComputeUnits::channel`]) and its wait
//!   for its turn to be assembled ([`ComputeUnits::wait_to_assemble`]);
//! - **naming** is `system::pane_names`'s, asked once here with the units'
//!   adapters, so the Processors pane's snapshot
//!   ([`ComputeUnits::snapshot`]) never formats a name.
//!
//! This is the unit's side of the one-way dependency `dds::compute`
//! states: it names the scheduler's types, and the scheduler names none of
//! the channels'.

use std::sync::Arc;
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use crate::dds::compute::{ComputeSnapshot, GpuTicket, RouteMode, ScheduledGpu, Scheduler};
use crate::dds::gpu_channel::{AssemblyTurn, GpuEncoderChannel, GpuUnit};
use crate::dds::DdsError;
use crate::system::{pane_names, GpuAdapter, PANE_NAME_CHARS};

/// The units XEarthLayer encodes on this session: the CPU, whose figure
/// the scheduler holds, and the GPUs started, with the scheduler that
/// decides among them.
pub struct ComputeUnits {
    /// Decides among `gpus`, made over their health and load.
    scheduler: Arc<Scheduler>,
    /// In `gpu.devices` order: unit `n` is the scheduler's GPU `n`.
    gpus: Vec<GpuUnit>,
    /// The Processors pane's name of each GPU, made once (final review).
    names: Vec<String>,
}

impl ComputeUnits {
    /// The CPU and `gpus`, in `gpu.devices` order, scheduled by `mode`,
    /// the GPUs' names told apart among themselves.
    pub fn new(mode: RouteMode, gpus: Vec<GpuUnit>) -> Self {
        Self::with_adapters(mode, gpus, &[])
    }

    /// [`new`](Self::new), the GPUs' names on the Processors pane told apart
    /// from every real adapter of `machine` too (Ruling 43): a unit whose
    /// twin is X-Plane's GPU shows its address, as the startup line names
    /// it.
    pub fn with_adapters(mode: RouteMode, gpus: Vec<GpuUnit>, machine: &[GpuAdapter]) -> Self {
        let adapters: Vec<GpuAdapter> = gpus.iter().map(|gpu| gpu.adapter.clone()).collect();
        let names = pane_names(&adapters, machine, PANE_NAME_CHARS);
        let scheduled = gpus
            .iter()
            .map(|gpu| ScheduledGpu {
                health: gpu.health().clone(),
                load: Arc::clone(&gpu.load),
            })
            .collect();
        Self {
            scheduler: Arc::new(Scheduler::new(mode, scheduled)),
            gpus,
            names,
        }
    }

    /// Tests only: the same registry, its scheduler reading `clock`
    /// ([`Scheduler::with_clock`]).
    #[cfg(test)]
    pub(crate) fn with_clock(
        mut self,
        clock: impl Fn() -> Instant + Send + Sync + 'static,
    ) -> Self {
        let scheduler = Arc::try_unwrap(self.scheduler)
            .unwrap_or_else(|_| panic!("a registry's own scheduler, not yet shared"));
        self.scheduler = Arc::new(scheduler.with_clock(clock));
        self
    }

    /// The CPU alone: `ispc` and `software`, and `auto` with no GPU.
    pub fn cpu_only() -> Self {
        Self::new(RouteMode::Auto, Vec::new())
    }

    /// The scheduler that decides among these units.
    pub fn scheduler(&self) -> &Arc<Scheduler> {
        &self.scheduler
    }

    /// The GPU units, in `gpu.devices` order.
    pub fn gpus(&self) -> &[GpuUnit] {
        &self.gpus
    }

    /// The channel a tile routed to a GPU is sent on: its GPU's, of its
    /// lane. `ticket` is one of this registry's scheduler.
    pub fn channel<'a>(&'a self, ticket: &GpuTicket) -> &'a GpuEncoderChannel {
        self.gpus[ticket.gpu()].channel(ticket.lane())
    }

    /// The tile's turn to be assembled (#532), before any of it is
    /// ([`GpuEncoderChannel::wait_to_assemble`]): a prefetch tile waits for
    /// one of its GPU's places, which its reservation then keeps, and is in
    /// its lane's queue depth from this wait. A ticket whose reservation
    /// was taken has no turn to wait for.
    ///
    /// # Errors
    ///
    /// The GPU's worker was shut down while the tile waited.
    pub async fn wait_to_assemble(
        &self,
        ticket: &mut GpuTicket,
        cancel: &CancellationToken,
    ) -> Result<AssemblyTurn, DdsError> {
        let channel = self.channel(ticket);
        match ticket.reservation_mut() {
            Some(reservation) => channel.wait_to_assemble(reservation, cancel).await,
            None => Ok(AssemblyTurn::Assemble(None)),
        }
    }

    /// The units now, for the dashboard: the scheduler's figures and
    /// records under these units' names ([`ComputeSnapshot::of`]). The
    /// CPU's threads and permits are the service's to fill.
    pub fn snapshot(&self, now: Instant) -> ComputeSnapshot {
        ComputeSnapshot::of(&self.scheduler, &self.names, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dds::compute::{Decision, GpuUnitLoad};
    use crate::dds::gpu_channel::{gpu_lanes, WorkerQueues};
    use crate::dds::gpu_health::SharedGpuHealth;
    use crate::dds::lane::GpuLane;
    use crate::system::GpuKind;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// A ready unit with `L` and `P`, sampled at `t0`, on channels no
    /// worker reads (the queues are returned to keep them open).
    fn unit(t0: Instant, index: usize, latency: u64, period: u64) -> (GpuUnit, WorkerQueues) {
        let (channels, queues) = gpu_lanes(4, 4, SharedGpuHealth::new(), CancellationToken::new());
        let unit = GpuUnit {
            adapter: GpuAdapter {
                name: format!("Test GPU {index}"),
                kind: GpuKind::Discrete,
                backend: "vulkan".to_string(),
                pci_bus: String::new(),
            },
            channels,
            load: Arc::new(GpuUnitLoad::new()),
        };
        unit.load.latency.record_at(ms(latency), t0);
        unit.load.period.record_at(ms(period), t0);
        unit.load.mark_ready();
        (unit, queues)
    }

    /// `auto` over `units` beside a CPU whose `C` is `cpu`, its scheduler's
    /// clock standing at `t0`, when every figure was sampled.
    fn auto(t0: Instant, units: Vec<GpuUnit>, cpu: u64) -> ComputeUnits {
        let units = ComputeUnits::new(RouteMode::Auto, units).with_clock(move || t0);
        units.scheduler().cpu().compress.record_at(ms(cpu), t0);
        units
    }

    /// The pane's names are made once, with the registry, from its units'
    /// adapters (final review: not every tick).
    #[test]
    fn the_snapshot_names_each_gpu_as_the_pane_shows_it() {
        let t0 = Instant::now();
        let (mut first, _q1) = unit(t0, 0, 10, 10);
        let (mut second, _q2) = unit(t0, 1, 10, 10);
        first.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        first.adapter.pci_bus = "0000:01:00.0".to_string();
        second.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        second.adapter.pci_bus = "0000:02:00.0".to_string();
        let units = auto(t0, vec![first, second], 30);
        let names: Vec<String> = units
            .snapshot(t0)
            .gpus
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, vec!["RTX 4090 01:00", "RTX 4090 02:00"]);
    }

    /// With the machine's adapters, a unit whose twin is X-Plane's GPU is
    /// named with its address, as the startup line names it (Ruling 43).
    /// Catches: the names told apart among the units alone.
    #[test]
    fn a_unit_beside_x_planes_twin_is_named_with_its_address() {
        let t0 = Instant::now();
        let (mut unit, _queues) = unit(t0, 0, 10, 10);
        unit.adapter.name = "NVIDIA GeForce RTX 4090".to_string();
        unit.adapter.pci_bus = "0000:02:00.0".to_string();
        let xplane = GpuAdapter {
            pci_bus: "0000:01:00.0".to_string(),
            ..unit.adapter.clone()
        };
        let machine = [xplane, unit.adapter.clone()];
        let units = ComputeUnits::with_adapters(RouteMode::Auto, vec![unit], &machine);
        assert_eq!(units.snapshot(t0).gpus[0].name, "RTX 4090 02:00");
    }

    /// A ticket's channel is its GPU's channel of its lane.
    #[test]
    fn a_tickets_channel_is_its_gpus_of_its_lane() {
        let t0 = Instant::now();
        let (first, _q1) = unit(t0, 0, 10, 10);
        let (second, _q2) = unit(t0, 1, 10, 10);
        first.health().fail("test: device lost");
        let units = auto(t0, vec![first, second], 25);
        for lane in GpuLane::ALL {
            let Decision::Gpu(ticket) = units.scheduler().decide(lane) else {
                panic!("the healthy GPU takes the tile");
            };
            assert_eq!(ticket.gpu(), 1);
            assert!(
                std::ptr::eq(units.channel(&ticket), units.gpus()[1].channel(lane)),
                "{lane:?}"
            );
        }
        let Decision::Gpu(ticket) = units.scheduler().decide(GpuLane::Demand) else {
            panic!("the healthy GPU is sooner: 10 against 25");
        };
        assert!(std::ptr::eq(
            units.channel(&ticket),
            &units.gpus()[1].channels.demand
        ));
    }

    /// The scheduler is made over the registry's units, in their order:
    /// its GPU `n` is unit `n`, by its health and its load, so what a
    /// unit's worker and callers publish is what the scheduler decides on
    /// and what the snapshot shows under that unit's name.
    /// Catches: the scheduler given copies, or the units in another order.
    #[test]
    fn the_scheduler_decides_among_the_registrys_units_in_their_order() {
        let t0 = Instant::now();
        let (first, _q1) = unit(t0, 0, 10, 10);
        let (second, _q2) = unit(t0, 1, 10, 10);
        let units = auto(t0, vec![first, second], 30);
        let scheduled = units.scheduler().gpus();
        assert_eq!(scheduled.len(), units.gpus().len());
        for (seen, unit) in scheduled.iter().zip(units.gpus()) {
            assert!(Arc::ptr_eq(&seen.load, &unit.load));
        }
        units.gpus()[1].health().fail("GPU device lost: test");
        assert!(scheduled[1].health.is_failed());
        assert!(!scheduled[0].health.is_failed());
        let _waiting = units.gpus()[0].load.reserve(GpuLane::Prefetch);
        let snapshot = units.snapshot(t0);
        assert_eq!(snapshot.gpus[0].name, "Test GPU 0");
        assert_eq!(snapshot.gpus[0].waiting, 1);
        assert_eq!(snapshot.failed_gpus(), 1);
        assert!(ComputeUnits::cpu_only().snapshot(t0).gpus.is_empty());
    }

    /// A demand tile routed to a GPU has no turn to wait for: it is
    /// assembled at once, with no place in the queue depth taken by a
    /// wait, and takes none of the places prefetch tiles wait for.
    /// Catches: demand made to wait its turn, or counted among the tiles
    /// assembled ahead.
    #[test]
    fn a_demand_ticket_has_no_turn_to_wait_for() {
        let t0 = Instant::now();
        let (gpu, _queues) = unit(t0, 0, 10, 10);
        let units = ComputeUnits::new(RouteMode::Forced, vec![gpu]).with_clock(move || t0);
        let Decision::Gpu(mut ticket) = units.scheduler().decide(GpuLane::Demand) else {
            panic!("forced to the GPU");
        };
        let turn = futures::FutureExt::now_or_never(
            units.wait_to_assemble(&mut ticket, &CancellationToken::new()),
        );
        assert!(
            matches!(turn, Some(Ok(AssemblyTurn::Assemble(None)))),
            "{turn:?}"
        );
        assert_eq!(units.gpus()[0].load.assembled_ahead(), 0);
    }

    /// A prefetch tile waits its turn through its GPU's channel, and a
    /// ticket whose reservation was taken has no turn to wait for.
    #[tokio::test]
    async fn a_ticket_waits_its_turn_on_its_gpus_channel() {
        let t0 = Instant::now();
        let (gpu, _queues) = unit(t0, 0, 10, 10);
        let units = ComputeUnits::new(RouteMode::Forced, vec![gpu]);
        let cancel = CancellationToken::new();
        let Decision::Gpu(mut prefetch) = units.scheduler().decide(GpuLane::Prefetch) else {
            panic!("forced to the GPU");
        };
        let turn = units.wait_to_assemble(&mut prefetch, &cancel).await;
        assert!(
            matches!(turn, Ok(AssemblyTurn::Assemble(Some(_)))),
            "a prefetch tile is in the depth from its wait: {turn:?}"
        );
        assert_eq!(units.gpus()[0].load.assembled_ahead(), 1);
        let taken = prefetch.take_reservation();
        let again = units.wait_to_assemble(&mut prefetch, &cancel).await;
        assert!(
            matches!(again, Ok(AssemblyTurn::Assemble(None))),
            "{again:?}"
        );
        drop(taken);
        assert_eq!(units.gpus()[0].load.assembled_ahead(), 0);
    }
}
