//! The executor lane a tile belongs to (#421): [`GpuLane`], which the
//! compute scheduler ([`compute`](super::compute)) and a GPU unit's
//! channels, upload slots and statistics ([`gpu_channel`](super::gpu_channel),
//! [`gpu_upload`](super::gpu_upload), [`gpu_stats`](super::gpu_stats)) all
//! name. It lives here, below them all, so none of them imports another
//! for it.

/// Which executor lane a tile, and the GPU channel that carries it, belongs
/// to (#421). A GPU's worker takes a demand request whenever it is free,
/// and a prefetch request only while the demand channel is empty and no
/// demand tile is coming (`gpu_channel`'s `next_take`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuLane {
    /// FUSE: X-Plane is waiting for the tile.
    Demand,
    /// Prefetch: nobody is waiting yet.
    Prefetch,
}

impl GpuLane {
    /// Both lanes, demand first.
    pub const ALL: [GpuLane; 2] = [GpuLane::Demand, GpuLane::Prefetch];

    /// The lane's place in per-lane arrays: demand 0, prefetch 1.
    pub fn index(self) -> usize {
        match self {
            Self::Demand => 0,
            Self::Prefetch => 1,
        }
    }

    /// The lane's name in the log.
    pub fn name(self) -> &'static str {
        match self {
            Self::Demand => "demand",
            Self::Prefetch => "prefetch",
        }
    }

    /// Whether the lane's requests have a deadline: only demand, for
    /// the FUSE timeout (#421). The queue-age valve
    /// (`gpu_channel::HangRule::waited_out`) and the hand-back of the queue
    /// behind a late tile apply to such a lane only; a prefetch request
    /// waits for the GPU.
    pub fn has_deadline(self) -> bool {
        matches!(self, Self::Demand)
    }
}
