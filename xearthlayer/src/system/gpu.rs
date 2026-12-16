//! GPU adapter enumeration: the `gpu-detect` preflight check's [`GpuInventory`], read by the service, the setup wizard and the diagnostics report (#475).
//!
//! Wraps `wgpu::Instance::enumerate_adapters` so callers don't have to
//! depend on wgpu types directly. Also provides the inverse mapping, from
//! an adapter to the entry of `gpu.devices` that selects it, so the
//! wizard's selection can round-trip back through `select_adapter` at
//! runtime.
//!
//! # Cost
//!
//! Enumeration takes a noticeable amount of time on multi-adapter
//! systems (observed ~30s on a host with NVIDIA + AMD + GL fallback)
//! because each adapter opens its driver to query info. Callers should
//! treat this as blocking I/O and either do it on a worker thread or
//! show a progress indicator.

use std::fmt;
use std::sync::{LazyLock, Mutex, PoisonError};
use thiserror::Error;

/// A GPU adapter classification, mirroring `wgpu::DeviceType` but without
/// leaking the wgpu type into our public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    /// Discrete GPU — typically high-performance, dedicated VRAM.
    Discrete,
    /// Integrated GPU — typically lower power, shared with system memory.
    Integrated,
    /// Virtual GPU (e.g., GPU passthrough in a VM).
    Virtual,
    /// Software/CPU rasterizer fallback (llvmpipe, WARP, etc.).
    Cpu,
    /// Could not be classified.
    Other,
}

impl GpuKind {
    /// Human-readable label suitable for wizard UI.
    pub fn display(self) -> &'static str {
        match self {
            GpuKind::Discrete => "Discrete",
            GpuKind::Integrated => "Integrated",
            GpuKind::Virtual => "Virtual",
            GpuKind::Cpu => "Software fallback",
            GpuKind::Other => "Other",
        }
    }
}

/// A single enumerated GPU adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuAdapter {
    /// Adapter name reported by the driver (e.g., "NVIDIA GeForce RTX 4070").
    pub name: String,
    /// Kind/class of the adapter.
    pub kind: GpuKind,
    /// Backend (Vulkan, Metal, DX12, GL, etc.) reported by wgpu, lowercased.
    pub backend: String,
}

impl GpuAdapter {
    /// Build a metadata-only `GpuAdapter` from a live `wgpu::Adapter`.
    pub fn from_wgpu(adapter: &wgpu::Adapter) -> Self {
        let info = adapter.get_info();
        Self {
            name: info.name,
            kind: gpu_kind_from(info.device_type),
            backend: format!("{:?}", info.backend).to_lowercase(),
        }
    }

    /// Compute the `gpu.devices` entry that will reselect this adapter via
    /// [`find_adapter`] at runtime.
    ///
    /// When the adapter's kind is unique within `all_adapters` and is
    /// either Integrated or Discrete, the kind keyword is preferred
    /// (`"integrated"` or `"discrete"`) — these are stable across driver
    /// updates and easy for users to read in their config file. When the
    /// kind is ambiguous (e.g., two discrete GPUs) or otherwise unhelpful
    /// (Virtual, Cpu, Other), the adapter name is returned so that
    /// the case-insensitive match in [`select_index`] (exact name first, then
    /// substring) picks it.
    ///
    /// The pairing of [`config_value`](Self::config_value) and
    /// [`select_index`] is enforced by `config_value_and_select_index_round_trip`
    /// — whenever you touch one, run the test to confirm the other still
    /// finds what was written.
    pub fn config_value(&self, all_adapters: &[GpuAdapter]) -> String {
        let same_kind_count = all_adapters.iter().filter(|a| a.kind == self.kind).count();
        match self.kind {
            GpuKind::Integrated if same_kind_count == 1 => "integrated".to_string(),
            GpuKind::Discrete if same_kind_count == 1 => "discrete".to_string(),
            _ => self.name.clone(),
        }
    }

    /// The name for display, without what drivers add to it: a trailing
    /// driver tag in brackets (Mesa's `(RADV NAVI31)`, llvmpipe's LLVM
    /// version), trademark marks, and the processor boilerplate Mesa reports
    /// for an APU (`16-Core Processor`). Display only: the configuration
    /// and the log keep [`name`](Self::name), which
    /// [`config_value`](Self::config_value) relies on.
    pub fn short_name(&self) -> String {
        // Trademark marks first, so `Graphics(TM)` is not taken for a tag.
        let unmarked = ["(R)", "(TM)", "®", "™"]
            .iter()
            .fold(self.name.clone(), |name, mark| name.replace(mark, ""));
        let mut name = unmarked.trim();
        if let (true, Some(open)) = (name.ends_with(')'), name.rfind('(')) {
            name = &name[..open];
        }
        let mut words: Vec<&str> = name.split_whitespace().collect();
        if words.last() == Some(&"Processor") {
            words.pop();
            if words.last().is_some_and(|w| is_core_count(w)) {
                words.pop();
            }
        }
        if words.is_empty() {
            self.name.clone()
        } else {
            words.join(" ")
        }
    }
}

/// `16-Core`, the core count Mesa's APU names carry before `Processor`.
fn is_core_count(word: &str) -> bool {
    word.strip_suffix("-Core")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl fmt::Display for GpuAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}, {})",
            self.name,
            self.kind.display(),
            self.backend
        )
    }
}

/// The adapter the encoder selected, with every adapter the host offered,
/// so an [`EncoderPolicy`](super::EncoderPolicy) can judge the choice
/// without enumerating again (#203).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuSelection {
    pub adapter: GpuAdapter,
    pub host: super::HardwareProfile,
}

/// Errors from [`find_adapter`] and related selection helpers.
#[derive(Debug, Error)]
pub enum GpuSelectError {
    /// No GPU adapters were visible at all (driver issue, headless host).
    #[error("No GPU adapters available")]
    NoneAvailable,
    /// At least one adapter was found, but none matched the selector.
    #[error("No GPU adapter matching '{gpu_device}'. Available adapters:\n{available}")]
    NoMatch {
        gpu_device: String,
        available: String,
    },
    /// Two entries of `gpu.devices` select one adapter (#487): one adapter
    /// is one unit.
    #[error("'{first}' and '{second}' in gpu.devices both select {adapter}: list each GPU once")]
    SameAdapter {
        first: String,
        second: String,
        adapter: String,
    },
}

/// Backends probed when enumerating GPU adapters.
///
/// Deliberately `PRIMARY` (Vulkan, Metal, DX12, WebGPU) and not `all()`.
/// `all()` additionally probes `SECONDARY`, which is GL alone, and
/// initialising GL on Linux opens the X display. See the test below.
const PROBE_BACKENDS: wgpu::Backends = wgpu::Backends::PRIMARY;

/// The environment variables that name a display server.
const DISPLAY_VARIABLES: [&str; 2] = ["DISPLAY", "WAYLAND_DISPLAY"];

/// Remove the display server from this process's environment, so that no
/// library it loads tries to connect to one (#358).
///
/// XEarthLayer never presents to a display: the GPU is a compute device and
/// the adapters are chosen by `gpu.devices`, not by whichever GPU drives
/// the desktop. Parts of the Vulkan stack still open the display inside
/// `vkCreateInstance` and `vkEnumeratePhysicalDevices`, whatever backends
/// wgpu asks for: Mesa's `VK_LAYER_MESA_device_select` asks the display
/// server which GPU is the default (two connections), and the NVIDIA ICD
/// opens it once. When the connection is refused, libxcb writes the server's
/// reason ("Authorization required, but no authorization protocol
/// specified") with a raw `write(2)` on fd 2, past `tracing`, onto the
/// dashboard. #255 removed the GL probe for the same reason; this closes the
/// Vulkan path. With no display named there is nothing to connect to, and
/// enumeration is spared the round trips.
///
/// Call it before any other thread exists: the environment is process-wide
/// and C code reads it without a lock.
pub fn disown_display() {
    for name in DISPLAY_VARIABLES {
        std::env::remove_var(name);
    }
}

/// The Vulkan loader's variable that names layers it must not load.
const LAYERS_DISABLE_VARIABLE: &str = "VK_LOADER_LAYERS_DISABLE";

/// Keep the Vulkan loader from loading implicit layers into this process
/// (#397).
///
/// The loader injects every enabled implicit layer into any process that
/// creates a Vulkan instance, and XEarthLayer creates one whenever it
/// enumerates GPUs. Implicit layers are overlays and capture tools meant for
/// games (MangoHud, OBS vkcapture, gamescope's WSI layer, the Steam overlay)
/// and the vendors' device-ordering layers (Mesa's device select, NVIDIA's
/// Optimus). XEarthLayer is a headless compute process that selects its own
/// adapters by `gpu.devices`, so it needs none of them, and MangoHud,
/// enabled system-wide with `MANGOHUD=1`, aborted the process with a double
/// free in its own thread. On a hybrid Radeon 890M and RTX 5070 laptop the
/// adapters listed, and their order, are the same with implicit layers off.
///
/// A value the user has set is left alone, as `configure_allocator` defers to
/// the user's `MALLOC_*` settings (#227). Loaders older than 1.3.234 ignore
/// the variable. Call it before any other thread exists, like
/// [`disown_display`].
pub fn exclude_implicit_vulkan_layers() {
    let current = std::env::var_os(LAYERS_DISABLE_VARIABLE);
    if let Some(value) = implicit_layers_setting(current.as_deref()) {
        std::env::set_var(LAYERS_DISABLE_VARIABLE, value);
    }
}

/// What [`exclude_implicit_vulkan_layers`] sets `VK_LOADER_LAYERS_DISABLE`
/// to, given its current value: `~implicit~` (the loader's name for every
/// implicit layer) when the user has not set it, else nothing.
fn implicit_layers_setting(current: Option<&std::ffi::OsStr>) -> Option<&'static str> {
    match current {
        Some(_) => None,
        None => Some("~implicit~"),
    }
}

/// Enumerate all GPU adapters as live `wgpu::Adapter` handles.
///
/// Most callers should prefer [`enumerate`] which returns metadata-only
/// `GpuAdapter` records. Use this when you need the live adapter to
/// call `request_device` on (e.g., the DDS GPU compressor).
///
/// **This is blocking and slow** (see module docs). Returns an empty
/// vector if no adapters are visible.
///
/// Every enumeration uses the process's one instance, one enumeration at a
/// time. Parallel tests crashed the Vulkan stack three ways (loader 1.4.309,
/// NVIDIA 620.73): creating instances concurrently (the loader jumped to
/// address 0 while another thread was in the NVIDIA ICD's `dlopen`),
/// enumerating one instance concurrently (the same in the NVIDIA driver's
/// `vkGetPhysicalDeviceProperties2`), and enumerating a fresh instance while
/// another instance's device was in use (the loader's `dlclose` of an ICD).
pub fn enumerate_raw() -> Vec<wgpu::Adapter> {
    static INSTANCE: LazyLock<Mutex<wgpu::Instance>> = LazyLock::new(|| {
        // No display handle: this is a headless compute probe, and wgpu 30
        // makes the choice explicit instead of defaulting it.
        Mutex::new(wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: PROBE_BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        }))
    });
    // A panic mid-enumeration leaves the instance as valid as before.
    let instance = INSTANCE.lock().unwrap_or_else(PoisonError::into_inner);
    pollster::block_on(instance.enumerate_adapters(PROBE_BACKENDS))
}

/// Enumerate all GPU adapters as metadata-only [`GpuAdapter`] records.
pub fn enumerate() -> Vec<GpuAdapter> {
    enumerate_raw().iter().map(GpuAdapter::from_wgpu).collect()
}

/// The GPU adapters this host offers, enumerated once (#475): each one
/// described, for the encoder policy and the reports, and openable, so the
/// service can create a device on a planned GPU without enumerating again.
/// The `gpu-detect` preflight check detects it; every reader takes it from
/// the bootstrap context.
#[derive(Debug, Clone, Default)]
pub struct GpuInventory {
    profile: super::HardwareProfile,
    /// The wgpu adapters, in `profile`'s order; empty for an inventory that
    /// only describes its adapters.
    handles: Vec<wgpu::Adapter>,
}

impl GpuInventory {
    /// Enumerates the adapters on the probe backends ([`enumerate_raw`]).
    /// Blocking, and slow on some hosts (see the module documentation): the
    /// one enumeration a process makes.
    pub fn detect() -> Self {
        Self::from_adapters(enumerate_raw())
    }

    /// The inventory of `adapters`, in their order.
    pub fn from_adapters(adapters: Vec<wgpu::Adapter>) -> Self {
        Self {
            profile: super::HardwareProfile::new(
                adapters.iter().map(GpuAdapter::from_wgpu).collect(),
            ),
            handles: adapters,
        }
    }

    /// Adapters described, none to open: a device asked of one is refused.
    /// For tests, which plan on described hosts and drive the paths where a
    /// GPU cannot be started.
    pub fn described(profile: super::HardwareProfile) -> Self {
        Self {
            profile,
            handles: Vec::new(),
        }
    }

    /// Every adapter, as the encoder policy reads them.
    pub fn profile(&self) -> &super::HardwareProfile {
        &self.profile
    }

    /// Every adapter, described.
    pub fn adapters(&self) -> &[GpuAdapter] {
        &self.profile.adapters
    }

    /// The wgpu adapter at `index` (an index into
    /// [`adapters`](Self::adapters)), to open a device on; `None` when the
    /// inventory only describes it.
    pub fn handle(&self, index: usize) -> Option<&wgpu::Adapter> {
        self.handles.get(index)
    }
}

/// Find a live `wgpu::Adapter` matching the given selector, one entry of
/// `gpu.devices` or `gpu.xplane_device`.
///
/// Selector semantics:
/// - `"integrated"` or `"discrete"` (case-insensitive): match by [`GpuKind`]
/// - anything else: the adapter whose name equals it (case-insensitive),
///   else the first whose name contains it
///
/// This is the inverse of [`GpuAdapter::config_value`] — they round-trip
/// for any adapter present in `adapters` (verified by the round-trip
/// test in this module).
pub fn find_adapter<'a>(
    adapters: &'a [wgpu::Adapter],
    gpu_device: &str,
) -> Result<&'a wgpu::Adapter, GpuSelectError> {
    if adapters.is_empty() {
        return Err(GpuSelectError::NoneAvailable);
    }
    let metadata: Vec<GpuAdapter> = adapters.iter().map(GpuAdapter::from_wgpu).collect();
    select_index(&metadata, gpu_device)
        .map(|idx| &adapters[idx])
        .ok_or_else(|| GpuSelectError::NoMatch {
            gpu_device: gpu_device.to_string(),
            available: list_adapters(&metadata),
        })
}

/// Pure selection logic operating on metadata-only adapter records.
///
/// Returns the index of the first adapter matching `gpu_device`, or
/// `None` if no match is found. Exposed at module visibility so the
/// round-trip test can verify the inverse of [`GpuAdapter::config_value`]
/// without needing live `wgpu::Adapter` instances.
fn select_index(adapters: &[GpuAdapter], gpu_device: &str) -> Option<usize> {
    let needle = gpu_device.to_lowercase();
    let target_kind = match needle.as_str() {
        "integrated" => Some(GpuKind::Integrated),
        "discrete" => Some(GpuKind::Discrete),
        _ => None,
    };
    if let Some(kind) = target_kind {
        adapters.iter().position(|a| a.kind == kind)
    } else {
        // An exact name first, so "RTX 4070" is not taken for "RTX 4070 Ti".
        adapters
            .iter()
            .position(|a| a.name.to_lowercase() == needle)
            .or_else(|| {
                adapters
                    .iter()
                    .position(|a| a.name.to_lowercase().contains(&needle))
            })
    }
}

/// The adapters as the selection errors list them, one per line.
fn list_adapters(adapters: &[GpuAdapter]) -> String {
    adapters
        .iter()
        .map(|a| format!("  - {a}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The index of the adapter `selector` names by [`find_adapter`]'s rule,
/// which 0.5.1's `texture.gpu_device` used (#487): the first of a kind for
/// `integrated` and `discrete`, else the adapter named exactly, else the
/// first whose name contains it.
pub fn select_adapter(adapters: &[GpuAdapter], selector: &str) -> Option<usize> {
    select_index(adapters, selector)
}

/// `gpu.devices`' value for every GPU but X-Plane's (#487).
pub const GPU_DEVICES_AUTO: &str = "auto";

/// `gpu.devices` (#487): the GPUs XEarthLayer encodes on with
/// `texture.compressor = gpu` or `auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuDevices {
    /// Every GPU except the one X-Plane renders with.
    Auto,
    /// These selectors, in order: `integrated`, `discrete`, or part of an
    /// adapter's name.
    List(Vec<String>),
}

/// Parses `gpu.devices`: `auto` alone, or comma-separated selectors, each
/// trimmed.
///
/// # Errors
///
/// No entry, an empty entry, `auto` inside a list, or one entry twice,
/// ignoring case.
pub fn parse_gpu_devices(value: &str) -> Result<GpuDevices, String> {
    if value.trim().eq_ignore_ascii_case(GPU_DEVICES_AUTO) {
        return Ok(GpuDevices::Auto);
    }
    if value.trim().is_empty() {
        return Err("must be auto or name at least one GPU".to_string());
    }
    let mut entries: Vec<String> = Vec::new();
    for entry in value.split(',').map(str::trim) {
        if entry.is_empty() {
            return Err("has an empty entry: separate GPUs with one comma".to_string());
        }
        if entry.eq_ignore_ascii_case(GPU_DEVICES_AUTO) {
            return Err("auto stands alone: it means every GPU but X-Plane's".to_string());
        }
        if entries.iter().any(|e| e.eq_ignore_ascii_case(entry)) {
            return Err(format!("names '{entry}' twice"));
        }
        entries.push(entry.to_string());
    }
    Ok(GpuDevices::List(entries))
}

/// The GPU X-Plane renders with (#487), which XEarthLayer leaves alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XplaneGpu {
    /// This adapter: named by `gpu.xplane_device`, or `assumed` (the one
    /// discrete GPU, or the integrated GPU when there is no discrete one).
    Known { index: usize, assumed: bool },
    /// No `gpu.xplane_device` and several discrete GPUs: any of them may be
    /// X-Plane's.
    OneOfTheDiscrete,
    /// None it could be: no GPU but software rasterisers.
    NotFound,
}

impl XplaneGpu {
    /// Whether adapter `index` is, or may be, X-Plane's.
    pub fn may_be(self, adapters: &[GpuAdapter], index: usize) -> bool {
        match self {
            Self::Known { index: xplane, .. } => xplane == index,
            Self::OneOfTheDiscrete => adapters
                .get(index)
                .is_some_and(|a| a.kind == GpuKind::Discrete),
            Self::NotFound => false,
        }
    }

    /// The GPU `texture.compressor = gpu` encodes on when `gpu.devices`
    /// leaves no other: X-Plane's, or the first discrete GPU when it may be
    /// any of them (0.5.1's `discrete`).
    pub fn fallback(self, adapters: &[GpuAdapter]) -> Option<usize> {
        match self {
            Self::Known { index, .. } => Some(index),
            Self::OneOfTheDiscrete => adapters.iter().position(|a| a.kind == GpuKind::Discrete),
            Self::NotFound => None,
        }
    }

    /// X-Plane's GPU for the startup line.
    pub fn describe(self, adapters: &[GpuAdapter]) -> String {
        match self {
            Self::Known { index, assumed } => {
                let name = adapters[index].short_name();
                if assumed {
                    format!("{name} (assumed)")
                } else {
                    name
                }
            }
            Self::OneOfTheDiscrete => {
                "one of the discrete GPUs (gpu.xplane_device not set)".to_string()
            }
            Self::NotFound => "no GPU found".to_string(),
        }
    }
}

/// Whether an adapter of `kind` renders or encodes: anything but a software
/// rasteriser posing as a GPU.
fn is_real_gpu(kind: GpuKind) -> bool {
    !matches!(kind, GpuKind::Cpu)
}

/// The GPU X-Plane renders with (#487): the adapter `xplane_device` names
/// by [`find_adapter`]'s rule; left empty, or naming no GPU (the policy
/// warns), the one discrete GPU, or the integrated GPU when there is no
/// discrete one. Assuming rather than knowing nothing keeps `auto` off the
/// GPU most likely to be X-Plane's.
pub fn xplane_gpu(adapters: &[GpuAdapter], xplane_device: &str) -> XplaneGpu {
    let setting = xplane_device.trim();
    if let Some(index) = (!setting.is_empty())
        .then(|| select_index(adapters, setting))
        .flatten()
    {
        return XplaneGpu::Known {
            index,
            assumed: false,
        };
    }
    let discrete: Vec<usize> = adapters
        .iter()
        .enumerate()
        .filter(|(_, a)| a.kind == GpuKind::Discrete)
        .map(|(i, _)| i)
        .collect();
    match discrete.as_slice() {
        [index] => XplaneGpu::Known {
            index: *index,
            assumed: true,
        },
        [] => adapters
            .iter()
            .position(|a| a.kind == GpuKind::Integrated)
            .map_or(XplaneGpu::NotFound, |index| XplaneGpu::Known {
                index,
                assumed: true,
            }),
        _ => XplaneGpu::OneOfTheDiscrete,
    }
}

/// The GPUs `gpu.devices` selects (#487).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuResolution {
    /// Indices into the adapters: in the list's order, or the adapters'
    /// for `auto`.
    pub found: Vec<usize>,
    /// Entries that match no GPU: a name no adapter contains, or a kind no
    /// adapter has.
    pub missing: Vec<String>,
    /// `integrated` or `discrete` entries whose only GPU of that kind is,
    /// or may be, X-Plane's.
    pub skipped: Vec<String>,
}

impl GpuResolution {
    /// The error `texture.compressor = gpu` stops on when an entry matches
    /// no GPU, listing the adapters there are; `None` when every one did.
    pub fn missing_error(&self, adapters: &[GpuAdapter]) -> Option<GpuSelectError> {
        (!self.missing.is_empty()).then(|| GpuSelectError::NoMatch {
            gpu_device: self.missing.join("', '"),
            available: list_adapters(adapters),
        })
    }
}

/// The kind `integrated` or `discrete` names, else `None` (a name).
fn keyword_kind(selector: &str) -> Option<GpuKind> {
    match selector.to_lowercase().as_str() {
        "integrated" => Some(GpuKind::Integrated),
        "discrete" => Some(GpuKind::Discrete),
        _ => None,
    }
}

/// The GPUs `devices` selects on `adapters`, X-Plane's being `xplane`
/// (#487). `auto` is every GPU that is not, and may not be, X-Plane's,
/// never a software rasteriser. In a list a name selects the adapter named
/// exactly, else the first whose name contains it, X-Plane's included (the policy warns), and
/// `integrated` or `discrete` the first GPU of that kind that is not, and
/// may not be, X-Plane's.
///
/// # Errors
///
/// Two entries that select one adapter.
pub fn resolve_gpus(
    adapters: &[GpuAdapter],
    devices: &GpuDevices,
    xplane: XplaneGpu,
) -> Result<GpuResolution, GpuSelectError> {
    let usable = |i: usize| is_real_gpu(adapters[i].kind) && !xplane.may_be(adapters, i);
    let mut resolution = GpuResolution::default();
    let entries = match devices {
        GpuDevices::Auto => {
            resolution.found = (0..adapters.len()).filter(|&i| usable(i)).collect();
            return Ok(resolution);
        }
        GpuDevices::List(entries) => entries,
    };
    let mut chosen: Vec<(usize, &str)> = Vec::new();
    for selector in entries {
        let kind = keyword_kind(selector);
        let index = match kind {
            Some(kind) => (0..adapters.len()).find(|&i| adapters[i].kind == kind && usable(i)),
            None => select_index(adapters, selector),
        };
        let Some(index) = index else {
            let only_x_planes = kind.is_some_and(|k| adapters.iter().any(|a| a.kind == k));
            if only_x_planes {
                resolution.skipped.push(selector.clone());
            } else {
                resolution.missing.push(selector.clone());
            }
            continue;
        };
        if let Some((_, first)) = chosen.iter().find(|(i, _)| *i == index) {
            return Err(GpuSelectError::SameAdapter {
                first: (*first).to_string(),
                second: selector.clone(),
                adapter: adapters[index].name.clone(),
            });
        }
        chosen.push((index, selector));
        resolution.found.push(index);
    }
    Ok(resolution)
}

fn gpu_kind_from(device_type: wgpu::DeviceType) -> GpuKind {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => GpuKind::Discrete,
        wgpu::DeviceType::IntegratedGpu => GpuKind::Integrated,
        wgpu::DeviceType::VirtualGpu => GpuKind::Virtual,
        wgpu::DeviceType::Cpu => GpuKind::Cpu,
        wgpu::DeviceType::Other => GpuKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind: GpuKind::Integrated,
            backend: "vulkan".to_string(),
        }
    }

    #[test]
    fn short_name_drops_driver_tags_trademarks_and_processor_boilerplate() {
        for (reported, short) in [
            (
                "AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)",
                "AMD Ryzen 9 9950X3D",
            ),
            ("AMD Radeon 780M (RADV PHOENIX)", "AMD Radeon 780M"),
            (
                "AMD Radeon RX 7900 XTX (RADV NAVI31)",
                "AMD Radeon RX 7900 XTX",
            ),
            (
                "Intel(R) UHD Graphics 770 (ADL-S GT1)",
                "Intel UHD Graphics 770",
            ),
            ("Intel® Arc™ A770 Graphics", "Intel Arc A770 Graphics"),
            ("AMD Ryzen 7 5700G Processor", "AMD Ryzen 7 5700G"),
            ("llvmpipe (LLVM 17.0.6, 256 bits)", "llvmpipe"),
            ("NVIDIA GeForce RTX 4080", "NVIDIA GeForce RTX 4080"),
            ("Apple M2 Max", "Apple M2 Max"),
        ] {
            assert_eq!(named(reported).short_name(), short, "{reported}");
        }
    }

    #[test]
    fn short_name_falls_back_to_the_full_name_when_nothing_is_left() {
        assert_eq!(named("(RADV UNKNOWN)").short_name(), "(RADV UNKNOWN)");
        assert_eq!(named("").short_name(), "");
    }

    #[test]
    fn short_name_leaves_the_name_itself_alone() {
        // config_value writes the full name, which select_index matches.
        let adapter = named("AMD Radeon 780M (RADV PHOENIX)");
        let _ = adapter.short_name();
        assert_eq!(adapter.name, "AMD Radeon 780M (RADV PHOENIX)");
    }

    #[test]
    fn probe_backends_exclude_gl() {
        // Regression guard for #255. The GL backend initialises EGL/GLX, which
        // opens the X display; with DISPLAY set but no reachable cookie libX11
        // writes "Authorization required" straight to fd 2, bypassing tracing
        // and corrupting the TUI. Nothing in the encode path needs GL.
        assert!(
            !PROBE_BACKENDS.contains(wgpu::Backends::GL),
            "GL must not be probed: it opens an X11 connection we never use"
        );
    }

    // `disown_display` and `exclude_implicit_vulkan_layers` change the
    // process environment, which other tests in this binary read through C
    // libraries while they run: their tests live in
    // `tests/process_environment.rs`, a process of their own (#397).

    #[test]
    fn implicit_layers_are_disabled_when_the_user_has_not_chosen() {
        assert_eq!(implicit_layers_setting(None), Some("~implicit~"));
    }

    #[test]
    fn a_users_own_layer_setting_is_left_alone() {
        // Including an empty value: the user set it, so it is theirs.
        for value in ["~all~", "VK_LAYER_KHRONOS_validation", ""] {
            assert_eq!(
                implicit_layers_setting(Some(std::ffi::OsStr::new(value))),
                None,
                "{value:?}"
            );
        }
    }

    #[test]
    fn probe_backends_cover_every_shipping_platform() {
        // Narrowing the probe must not cost us a platform: Linux needs Vulkan,
        // macOS needs Metal, and Windows (planned) needs DX12.
        for backend in [
            wgpu::Backends::VULKAN,
            wgpu::Backends::METAL,
            wgpu::Backends::DX12,
        ] {
            assert!(
                PROBE_BACKENDS.contains(backend),
                "shipping platform backend {backend:?} must be probed"
            );
        }
    }

    fn adapter(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
        }
    }

    #[test]
    fn config_value_uses_kind_keyword_when_unique() {
        let adapters = vec![
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ];
        assert_eq!(adapters[0].config_value(&adapters), "integrated");
        assert_eq!(adapters[1].config_value(&adapters), "discrete");
    }

    #[test]
    fn config_value_falls_back_to_name_when_kind_ambiguous() {
        // Two discrete GPUs: kind keyword can't disambiguate, so the
        // wizard must write the full name to ensure the right one is
        // selected at runtime.
        let adapters = vec![
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
            adapter("NVIDIA Quadro P2000", GpuKind::Discrete),
        ];
        assert_eq!(
            adapters[0].config_value(&adapters),
            "NVIDIA GeForce RTX 4070"
        );
        assert_eq!(adapters[1].config_value(&adapters), "NVIDIA Quadro P2000");
    }

    #[test]
    fn config_value_uses_name_for_software_fallback() {
        // Software/Cpu/Virtual/Other adapters are never selectable by
        // kind keyword (the encoder doesn't know those words), so we
        // always emit the name.
        let adapters = vec![adapter("llvmpipe (LLVM 17)", GpuKind::Cpu)];
        assert_eq!(adapters[0].config_value(&adapters), "llvmpipe (LLVM 17)");
    }

    #[test]
    fn display_renders_all_three_fields() {
        let a = adapter("Intel Arc A770", GpuKind::Discrete);
        assert_eq!(a.to_string(), "Intel Arc A770 (Discrete, vulkan)");
    }

    #[test]
    fn select_index_matches_kind_keyword() {
        let adapters = vec![
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ];
        assert_eq!(select_index(&adapters, "integrated"), Some(0));
        assert_eq!(select_index(&adapters, "INTEGRATED"), Some(0));
        assert_eq!(select_index(&adapters, "discrete"), Some(1));
    }

    #[test]
    fn select_index_matches_name_substring_case_insensitive() {
        let adapters = vec![
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ];
        assert_eq!(select_index(&adapters, "rtx"), Some(1));
        assert_eq!(select_index(&adapters, "RADEON"), Some(0));
    }

    #[test]
    fn select_index_prefers_an_exact_name_to_a_longer_one_containing_it() {
        let adapters = vec![
            adapter("NVIDIA GeForce RTX 4070 Ti", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ];
        assert_eq!(select_index(&adapters, "NVIDIA GeForce RTX 4070"), Some(1));
        assert_eq!(
            select_index(&adapters, "nvidia geforce rtx 4070 ti"),
            Some(0)
        );
        assert_eq!(select_index(&adapters, "4070"), Some(0));
    }

    #[test]
    fn select_index_returns_none_for_no_match() {
        let adapters = vec![adapter("Intel UHD 630", GpuKind::Integrated)];
        assert_eq!(select_index(&adapters, "discrete"), None);
        assert_eq!(select_index(&adapters, "nvidia"), None);
    }

    #[test]
    fn config_value_and_select_index_round_trip() {
        // For every adapter in every realistic enumeration shape, the
        // config_value we'd write to config.ini must round-trip back to
        // the same adapter via select_index. This is the SSOT guarantee
        // that pairs the wizard (config_value) with the encoder
        // (find_adapter / select_index).
        let scenarios = vec![
            // Typical multi-GPU laptop / workstation
            vec![
                adapter("AMD Radeon Graphics", GpuKind::Integrated),
                adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
            ],
            // Dual-discrete render farm
            vec![
                adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
                adapter("NVIDIA Quadro P2000", GpuKind::Discrete),
            ],
            // Single GPU
            vec![adapter("Intel Arc A770", GpuKind::Discrete)],
            // Headless / software fallback
            vec![adapter("llvmpipe (LLVM 17)", GpuKind::Cpu)],
            // Mixed kinds with a virtual adapter (cloud GPU passthrough)
            vec![
                adapter("Intel UHD Graphics 630", GpuKind::Integrated),
                adapter("Virtual GPU", GpuKind::Virtual),
                adapter("NVIDIA Tesla T4", GpuKind::Discrete),
            ],
        ];
        for adapters in scenarios {
            for (i, adapter) in adapters.iter().enumerate() {
                let cv = adapter.config_value(&adapters);
                let idx = select_index(&adapters, &cv).unwrap_or_else(|| {
                    panic!(
                        "config_value '{}' for {:?} did not round-trip via select_index",
                        cv, adapter
                    )
                });
                assert_eq!(
                    idx, i,
                    "config_value '{}' selected index {} but {:?} is at index {}",
                    cv, idx, adapter, i
                );
            }
        }
    }

    #[test]
    fn gpu_kind_display_strings() {
        assert_eq!(GpuKind::Discrete.display(), "Discrete");
        assert_eq!(GpuKind::Integrated.display(), "Integrated");
        assert_eq!(GpuKind::Virtual.display(), "Virtual");
        assert_eq!(GpuKind::Cpu.display(), "Software fallback");
        assert_eq!(GpuKind::Other.display(), "Other");
    }

    fn list(entries: &[&str]) -> GpuDevices {
        GpuDevices::List(entries.iter().map(|e| e.to_string()).collect())
    }

    #[test]
    fn gpu_devices_is_auto_or_a_list_of_selectors() {
        assert_eq!(parse_gpu_devices("auto").unwrap(), GpuDevices::Auto);
        assert_eq!(parse_gpu_devices(" AUTO ").unwrap(), GpuDevices::Auto);
        assert_eq!(
            parse_gpu_devices("integrated").unwrap(),
            list(&["integrated"])
        );
        assert_eq!(
            parse_gpu_devices(" integrated , RTX 5090 ").unwrap(),
            list(&["integrated", "RTX 5090"])
        );
    }

    /// No entry, an empty entry, `auto` inside a list, or an entry twice:
    /// none is a set of GPUs the user meant (#487).
    #[test]
    fn gpu_devices_refuses_what_is_no_set_of_gpus() {
        for value in [
            "",
            "   ",
            "integrated,,discrete",
            "integrated,",
            ",discrete",
            "auto, integrated",
        ] {
            assert!(parse_gpu_devices(value).is_err(), "{value:?}");
        }
        let twice = parse_gpu_devices("Radeon, radeon").unwrap_err();
        assert!(twice.contains("twice"), "{twice}");
    }

    fn igpu_and_dgpu() -> Vec<GpuAdapter> {
        vec![
            adapter("AMD Radeon 890M", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 5070", GpuKind::Discrete),
        ]
    }

    /// The setting names X-Plane's GPU; left empty, or naming no GPU (a
    /// card replaced since), the one discrete GPU is assumed, else the
    /// integrated GPU; with several discrete GPUs it cannot be told (#487).
    #[test]
    fn x_planes_gpu_is_the_setting_or_the_assumption() {
        let host = igpu_and_dgpu();
        assert_eq!(
            xplane_gpu(&host, "Radeon"),
            XplaneGpu::Known {
                index: 0,
                assumed: false
            }
        );
        assert_eq!(
            xplane_gpu(&host, "Tesla"),
            XplaneGpu::Known {
                index: 1,
                assumed: true
            },
            "a setting that names no GPU falls back on the assumption"
        );
        assert_eq!(
            xplane_gpu(&host, ""),
            XplaneGpu::Known {
                index: 1,
                assumed: true
            }
        );
        let igpu_only = [adapter("AMD Radeon 780M", GpuKind::Integrated)];
        assert_eq!(
            xplane_gpu(&igpu_only, " "),
            XplaneGpu::Known {
                index: 0,
                assumed: true
            }
        );
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let unknown = xplane_gpu(&two_discrete, "");
        assert_eq!(unknown, XplaneGpu::OneOfTheDiscrete);
        assert!(unknown.may_be(&two_discrete, 0) && unknown.may_be(&two_discrete, 2));
        assert!(!unknown.may_be(&two_discrete, 1));
        assert_eq!(unknown.fallback(&two_discrete), Some(0));
        assert_eq!(
            xplane_gpu(&[adapter("llvmpipe", GpuKind::Cpu)], ""),
            XplaneGpu::NotFound
        );
        assert_eq!(xplane_gpu(&[], ""), XplaneGpu::NotFound);
        assert_eq!(
            XplaneGpu::Known {
                index: 1,
                assumed: true
            }
            .describe(&host),
            "NVIDIA GeForce RTX 5070 (assumed)"
        );
        assert_eq!(
            XplaneGpu::Known {
                index: 0,
                assumed: false
            }
            .describe(&host),
            "AMD Radeon 890M"
        );
    }

    /// `auto` is every GPU but X-Plane's, never a software rasteriser, and
    /// none of the discrete GPUs when X-Plane's cannot be told.
    #[test]
    fn auto_selects_every_gpu_but_x_planes() {
        let host = igpu_and_dgpu();
        let x = xplane_gpu(&host, "");
        assert_eq!(
            resolve_gpus(&host, &GpuDevices::Auto, x).unwrap().found,
            vec![0]
        );
        let named = xplane_gpu(&host, "Radeon");
        assert_eq!(
            resolve_gpus(&host, &GpuDevices::Auto, named).unwrap().found,
            vec![1]
        );
        let mut with_llvmpipe = host.clone();
        with_llvmpipe.push(adapter("llvmpipe (LLVM 17)", GpuKind::Cpu));
        assert_eq!(
            resolve_gpus(&with_llvmpipe, &GpuDevices::Auto, x)
                .unwrap()
                .found,
            vec![0]
        );
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let unknown = xplane_gpu(&two_discrete, "");
        assert_eq!(
            resolve_gpus(&two_discrete, &GpuDevices::Auto, unknown)
                .unwrap()
                .found,
            vec![1]
        );
        let told = xplane_gpu(&two_discrete, "RTX 5090");
        assert_eq!(
            resolve_gpus(&two_discrete, &GpuDevices::Auto, told)
                .unwrap()
                .found,
            vec![1, 2]
        );
    }

    /// In a list, `integrated` and `discrete` never match X-Plane's GPU, a
    /// name may, and a name that matches nothing is missing (#487).
    #[test]
    fn a_list_selects_by_name_and_by_kind_but_never_x_planes_by_kind() {
        let host = igpu_and_dgpu();
        let x = xplane_gpu(&host, "");
        let both = resolve_gpus(&host, &list(&["discrete", "integrated"]), x).unwrap();
        assert_eq!(both.found, vec![0]);
        assert_eq!(
            both.skipped,
            vec!["discrete"],
            "only X-Plane's GPU is discrete"
        );
        let named = resolve_gpus(&host, &list(&["RTX 5070", "Tesla"]), x).unwrap();
        assert_eq!(named.found, vec![1], "a name may select X-Plane's GPU");
        assert_eq!(named.missing, vec!["Tesla"]);
        let text = named
            .missing_error(&host)
            .expect("Tesla matched nothing")
            .to_string();
        assert!(
            text.contains("Tesla") && text.contains("RTX 5070"),
            "{text}"
        );
        let lone = [adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete)];
        let none_integrated =
            resolve_gpus(&lone, &list(&["integrated"]), xplane_gpu(&lone, "")).unwrap();
        assert_eq!(
            none_integrated.missing,
            vec!["integrated"],
            "no GPU of that kind at all"
        );
        assert!(GpuResolution::default().missing_error(&host).is_none());
    }

    /// One adapter is one unit: two entries that select it are refused,
    /// naming both and the adapter.
    #[test]
    fn two_entries_of_one_adapter_are_refused() {
        let host = igpu_and_dgpu();
        let x = xplane_gpu(&host, "");
        let error = resolve_gpus(&host, &list(&["RTX", "NVIDIA"]), x).unwrap_err();
        assert!(
            matches!(error, GpuSelectError::SameAdapter { .. }),
            "{error:?}"
        );
        let text = error.to_string();
        assert!(
            text.contains("'RTX'") && text.contains("'NVIDIA'") && text.contains("RTX 5070"),
            "{text}"
        );
    }

    /// `discrete` with two discrete GPUs and no `xplane_device`: either may
    /// be X-Plane's, so the entry is skipped, never selected (#487).
    #[test]
    fn discrete_is_skipped_when_any_discrete_gpu_may_be_x_planes() {
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let unknown = xplane_gpu(&two_discrete, "");
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), unknown).unwrap();
        assert!(resolution.found.is_empty(), "{resolution:?}");
        assert_eq!(resolution.skipped, vec!["discrete"]);
        assert!(resolution.missing.is_empty());
    }

    /// `discrete` with two discrete GPUs and `xplane_device` naming one of
    /// them: the other discrete GPU is selected (#487).
    #[test]
    fn discrete_selects_the_discrete_gpu_x_plane_does_not_render_with() {
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let told = xplane_gpu(&two_discrete, "RTX 5090");
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), told).unwrap();
        assert_eq!(resolution.found, vec![2]);
        assert!(resolution.skipped.is_empty() && resolution.missing.is_empty());
        let told = xplane_gpu(&two_discrete, "RTX 4090");
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), told).unwrap();
        assert_eq!(resolution.found, vec![0]);
    }

    /// Two integrated GPUs and no discrete one: X-Plane's is assumed to be
    /// the first, and `integrated` selects the second (#487).
    #[test]
    fn integrated_selects_the_integrated_gpu_x_plane_does_not_render_with() {
        let two_integrated = [
            adapter("Intel UHD Graphics 770", GpuKind::Integrated),
            adapter("AMD Radeon 780M", GpuKind::Integrated),
        ];
        let x = xplane_gpu(&two_integrated, "");
        assert_eq!(
            x,
            XplaneGpu::Known {
                index: 0,
                assumed: true
            }
        );
        let resolution = resolve_gpus(&two_integrated, &list(&["integrated"]), x).unwrap();
        assert_eq!(resolution.found, vec![1]);
        assert!(resolution.skipped.is_empty() && resolution.missing.is_empty());
    }

    /// A described inventory names its adapters and opens none: what tests
    /// hand the checks and the builder (#475).
    #[test]
    fn a_described_inventory_names_its_gpus_and_opens_none() {
        let inventory =
            GpuInventory::described(crate::system::HardwareProfile::new(igpu_and_dgpu()));
        assert_eq!(inventory.adapters(), igpu_and_dgpu().as_slice());
        assert_eq!(inventory.profile().adapters, igpu_and_dgpu());
        assert!(inventory.handle(0).is_none() && inventory.handle(1).is_none());
        let empty = GpuInventory::from_adapters(Vec::new());
        assert!(empty.adapters().is_empty() && empty.handle(0).is_none());
        assert!(GpuInventory::default().adapters().is_empty());
    }

    /// Each adapter detected is described as wgpu reports it, in order, and
    /// can be opened. Enumerates: by hand.
    #[test]
    #[ignore]
    fn a_detected_inventory_describes_what_it_can_open() {
        let inventory = GpuInventory::detect();
        for (index, described) in inventory.adapters().iter().enumerate() {
            let handle = inventory
                .handle(index)
                .expect("every detected adapter can be opened");
            assert_eq!(&GpuAdapter::from_wgpu(handle), described);
        }
    }

    #[test]
    fn select_adapter_is_find_adapters_rule() {
        let host = igpu_and_dgpu();
        assert_eq!(select_adapter(&host, "discrete"), Some(1));
        assert_eq!(select_adapter(&host, "integrated"), Some(0));
        assert_eq!(select_adapter(&host, "rtx"), Some(1));
        assert_eq!(select_adapter(&host, "Tesla"), None);
    }
}
