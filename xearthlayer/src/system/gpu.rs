//! GPU adapter enumeration: the `gpu-detect` preflight check's [`GpuInventory`], read by the service, the setup wizard and the diagnostics report (#475).
//!
//! Wraps `wgpu::Instance::enumerate_adapters` so callers don't have to
//! depend on wgpu types directly. Also provides the inverse mapping, from
//! an adapter to the entry of `gpu.devices` that selects it
//! ([`GpuAdapter::config_value`]), so the wizard's selection reads back to
//! the GPUs chosen.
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
    /// The PCI address the driver reports (#487), as wgpu formats it
    /// (`0000:01:00.0`), lower-case; empty when the driver reports none (no
    /// Vulkan `VK_EXT_pci_bus_info`, Metal). It tells identical GPUs apart.
    pub pci_bus: String,
}

impl GpuAdapter {
    /// Build a metadata-only `GpuAdapter` from a live `wgpu::Adapter`.
    pub fn from_wgpu(adapter: &wgpu::Adapter) -> Self {
        Self::from_info(&adapter.get_info())
    }

    fn from_info(info: &wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name.clone(),
            kind: gpu_kind_from(info.device_type),
            backend: format!("{:?}", info.backend).to_lowercase(),
            pci_bus: info.device_pci_bus_id.to_ascii_lowercase(),
        }
    }

    /// The `gpu.devices` or `gpu.xplane_device` entry that selects this
    /// adapter again ([`select_index`]).
    ///
    /// The kind keyword (`integrated`, `discrete`) when its kind is unique
    /// in `all_adapters`: stable across driver updates and readable. Else
    /// its name, unless another adapter shares that name (ignoring case) or
    /// the name holds a comma, which a list cannot carry: then its `pci:`
    /// address when the driver reports one (#487). With neither, the name,
    /// which selects the first of its name; the wizard's read-back drops it.
    ///
    /// The pairing with [`select_index`] is enforced by
    /// `config_value_and_select_index_round_trip`.
    pub fn config_value(&self, all_adapters: &[GpuAdapter]) -> String {
        let same_kind_count = all_adapters.iter().filter(|a| a.kind == self.kind).count();
        match self.kind {
            GpuKind::Integrated if same_kind_count == 1 => "integrated".to_string(),
            GpuKind::Discrete if same_kind_count == 1 => "discrete".to_string(),
            _ => {
                let shared = all_adapters
                    .iter()
                    .filter(|a| a.name.eq_ignore_ascii_case(&self.name))
                    .count()
                    > 1;
                if (shared || self.name.contains(',')) && !self.pci_bus.is_empty() {
                    format!("{PCI_SELECTOR_PREFIX}{}", self.pci_bus)
                } else {
                    self.name.clone()
                }
            }
        }
    }

    /// [`short_name`](Self::short_name), with the PCI address when another
    /// adapter of `adapters` (which holds this one) has the same short name
    /// and this one has an address (#487): how the startup line and
    /// X-Plane's GPU name an adapter, so two of one model are told apart.
    pub fn distinct_name(&self, adapters: &[GpuAdapter]) -> String {
        let short = self.short_name();
        let alike = adapters.iter().filter(|a| a.short_name() == short).count();
        if alike > 1 && !self.pci_bus.is_empty() {
            format!("{short} ({})", self.pci_bus)
        } else {
            short
        }
    }

    /// The name the dashboard's Processors pane shows (final review): the
    /// short name without vendor words (`NVIDIA`, `GeForce`, `AMD`,
    /// `Intel`), without `Radeon` before `RX` (the RX names it) and without
    /// `Graphics` when other words remain. An integrated adapter named
    /// after its CPU (Mesa names an APU's GPU after the processor), or only
    /// `Radeon`, is shown as the integrated GPU it is: `Radeon iGPU`,
    /// `Intel iGPU`, else `iGPU`. Display only.
    pub fn pane_name(&self) -> String {
        const VENDOR_WORDS: [&str; 4] = ["NVIDIA", "GeForce", "AMD", "Intel"];
        const CPU_WORDS: [&str; 5] = ["Ryzen", "Core", "Xeon", "EPYC", "Processor"];
        let short = self.short_name();
        let words: Vec<&str> = short.split_whitespace().collect();
        let amd = words
            .iter()
            .any(|w| matches!(*w, "AMD" | "Ryzen" | "Radeon"));
        let intel = words.contains(&"Intel");
        let mut rest: Vec<&str> = words
            .iter()
            .copied()
            .skip_while(|w| VENDOR_WORDS.contains(w))
            .collect();
        if rest.first() == Some(&"Radeon") && rest.get(1) == Some(&"RX") {
            rest.remove(0);
        }
        if rest.len() > 1 {
            rest.retain(|w| *w != "Graphics");
        }
        let generic = rest.is_empty() || rest == ["Radeon"] || rest == ["Graphics"];
        let names_a_cpu = rest.iter().any(|w| CPU_WORDS.contains(w));
        if self.kind == GpuKind::Integrated && (generic || names_a_cpu) {
            return if amd {
                "Radeon iGPU"
            } else if intel {
                "Intel iGPU"
            } else {
                "iGPU"
            }
            .to_string();
        }
        if rest.is_empty() {
            short
        } else {
            rest.join(" ")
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
        let unmarked = ["(R)", "(TM)", "(tm)", "®", "™"]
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
            "{} ({}, {}",
            self.name,
            self.kind.display(),
            self.backend
        )?;
        if !self.pci_bus.is_empty() {
            write!(f, ", pci {}", self.pci_bus)?;
        }
        f.write_str(")")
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

    /// The inventory of `adapters`, in their order, one adapter per card
    /// (#487): a card two Vulkan drivers both report (amdvlk and RADV) is
    /// kept once, as the first enumerated, and each one dropped is logged at
    /// debug.
    pub fn from_adapters(adapters: Vec<wgpu::Adapter>) -> Self {
        let infos: Vec<wgpu::AdapterInfo> = adapters.iter().map(wgpu::Adapter::get_info).collect();
        let cards: Vec<CardId> = infos.iter().map(CardId::of).collect();
        let kept = one_adapter_per_card(&cards);
        let mut described = Vec::with_capacity(kept.len());
        let mut handles = Vec::with_capacity(kept.len());
        for (index, adapter) in adapters.into_iter().enumerate() {
            if kept.contains(&index) {
                described.push(GpuAdapter::from_info(&infos[index]));
                handles.push(adapter);
            } else {
                tracing::debug!(
                    adapter = %infos[index].name,
                    backend = ?infos[index].backend,
                    pci = %infos[index].device_pci_bus_id,
                    "GPU reported twice (two drivers for one card): kept the first"
                );
            }
        }
        Self {
            profile: super::HardwareProfile::new(described),
            handles,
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

/// What makes an adapter one physical card (#487): its vendor, its device
/// and its PCI address.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CardId {
    vendor: u32,
    device: u32,
    pci_bus: String,
}

impl CardId {
    fn of(info: &wgpu::AdapterInfo) -> Self {
        Self {
            vendor: info.vendor,
            device: info.device,
            pci_bus: info.device_pci_bus_id.to_ascii_lowercase(),
        }
    }
}

/// The adapters to keep, as indices into `cards` (#487): each card once, as
/// the first adapter that reports it; an adapter with no address is kept,
/// since nothing says which card it is.
fn one_adapter_per_card(cards: &[CardId]) -> Vec<usize> {
    (0..cards.len())
        .filter(|&i| cards[i].pci_bus.is_empty() || !cards[..i].contains(&cards[i]))
        .collect()
}

/// Find a live `wgpu::Adapter` matching the given selector, one entry of
/// `gpu.devices` or `gpu.xplane_device`.
///
/// Selector semantics: the first adapter [`matching_adapters`] gives:
/// - `pci:<address>`: the adapter at that PCI address (#487)
/// - `"integrated"` or `"discrete"` (case-insensitive): match by [`GpuKind`]
/// - anything else: the adapter whose name equals it (case-insensitive),
///   else the first whose name contains it
///
/// This is the inverse of [`GpuAdapter::config_value`]: they round-trip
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

/// The index of the first adapter `gpu_device` matches
/// ([`matching_adapters`]), or `None`.
fn select_index(adapters: &[GpuAdapter], gpu_device: &str) -> Option<usize> {
    matching_adapters(adapters, gpu_device).first().copied()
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
/// first whose name contains it. Production selects through
/// [`matching_adapters`], [`xplane_gpu`] and [`resolve_gpus`]; this is
/// 0.5.1's rule, kept for the migration tests that check a 0.5.1 file still
/// selects the GPU it selected then.
pub fn select_adapter(adapters: &[GpuAdapter], selector: &str) -> Option<usize> {
    select_index(adapters, selector)
}

/// The prefix of a selector that names an adapter by its PCI address (#487).
pub const PCI_SELECTOR_PREFIX: &str = "pci:";

/// What a malformed `pci:` selector is told.
fn pci_error(selector: &str) -> String {
    format!(
        "'{selector}' is not a PCI address: write pci:0000:01:00.0, or pci:01:00.0 as lspci \
         prints it (xearthlayer diagnostics lists each GPU's)"
    )
}

/// A `pci:` selector's address in wgpu's form (#487): `domain:bus:device.function`,
/// lower-case, each part read by value and written as wgpu writes it (the
/// domain in at least four digits, `0000` when the selector has none, as
/// `lspci` prints it). `None` when `selector` is not a
/// `pci:` selector; `Some(Err)` when its address is malformed.
fn pci_address(selector: &str) -> Option<Result<String, String>> {
    let selector = selector.trim();
    let prefix = selector.get(..PCI_SELECTOR_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(PCI_SELECTOR_PREFIX) {
        return None;
    }
    let address = selector[PCI_SELECTOR_PREFIX.len()..].to_ascii_lowercase();
    let hex = |part: &str, most: usize| {
        !part.is_empty() && part.len() <= most && part.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let parsed = address.rsplit_once('.').and_then(|(head, function)| {
        let parts: Vec<&str> = head.split(':').collect();
        let (domain, bus, device) = match parts.as_slice() {
            [bus, device] => ("0000", *bus, *device),
            [domain, bus, device] => (*domain, *bus, *device),
            _ => return None,
        };
        let function_ok = function.len() == 1 && matches!(function.as_bytes()[0], b'0'..=b'7');
        if !(hex(domain, 8) && hex(bus, 2) && hex(device, 2) && function_ok) {
            return None;
        }
        // By value, as wgpu writes them: `00000` is domain 0.
        let value = |part: &str| u32::from_str_radix(part, 16).ok();
        Some(format!(
            "{:04x}:{:02x}:{:02x}.{function}",
            value(domain)?,
            value(bus)?,
            value(device)?
        ))
    });
    Some(parsed.ok_or_else(|| pci_error(selector)))
}

/// Whether `selector` can stand in `gpu.xplane_device` or `gpu.devices`
/// (#487): every selector can but a `pci:` selector that is not an address.
/// Checked when the configuration is read and by `config set`.
///
/// # Errors
///
/// A malformed `pci:` address, with the forms it takes.
pub fn check_gpu_selector(selector: &str) -> Result<(), String> {
    match pci_address(selector) {
        Some(Err(e)) => Err(e),
        _ => Ok(()),
    }
}

/// Every adapter `selector` matches, in the adapters' order (#487), none
/// for an empty selector, which names nothing:
/// - `pci:<address>`: the adapter that reports that address (none for a
///   malformed one, which the configuration refuses anyway);
/// - `integrated` or `discrete` (any case): every adapter of that kind;
/// - anything else: every adapter named exactly so (ignoring case), else
///   every adapter whose name contains it, so `RTX 4070` is not taken for
///   an `RTX 4070 Ti`.
///
/// X-Plane's GPU is all of them ([`xplane_gpu`]); a `gpu.devices` entry and
/// 0.5.1's rule ([`select_adapter`]) take the first.
pub fn matching_adapters(adapters: &[GpuAdapter], selector: &str) -> Vec<usize> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Vec::new();
    }
    let all = |matches: &dyn Fn(&GpuAdapter) -> bool| -> Vec<usize> {
        (0..adapters.len())
            .filter(|&i| matches(&adapters[i]))
            .collect()
    };
    if let Some(address) = pci_address(selector) {
        return match address {
            Ok(address) => all(&|a: &GpuAdapter| {
                !a.pci_bus.is_empty() && a.pci_bus.eq_ignore_ascii_case(&address)
            }),
            Err(_) => Vec::new(),
        };
    }
    if let Some(kind) = keyword_kind(selector) {
        return all(&|a: &GpuAdapter| a.kind == kind);
    }
    let needle = selector.to_lowercase();
    let exact = all(&|a: &GpuAdapter| a.name.to_lowercase() == needle);
    if !exact.is_empty() {
        return exact;
    }
    all(&|a: &GpuAdapter| a.name.to_lowercase().contains(&needle))
}

/// Characters of a GPU's name on the dashboard's Processors pane (Ruling 42):
/// the name column's greatest width, which [`pane_names`] fits names into.
pub const PANE_NAME_CHARS: usize = 16;

/// The Processors pane's names for `units` (final review, Ruling 43), at most
/// `max_chars` characters each: each [`GpuAdapter::pane_name`], and a GPU
/// whose model another real adapter of `machine` or another unit shares
/// told apart by its PCI `bus:device` (`01:00`, no domain; `.f` when the
/// function is not 0 or two share a bus and device), or, with no address,
/// by number among the units of that model without one (`#1`, `#2`). A
/// name too long is cut in its model, with `…`, never in what tells it
/// apart; names that still come out alike are numbered by unit (`#3`).
/// Against `machine`, as [`GpuAdapter::distinct_name`] names an adapter on
/// the startup line: a unit whose twin is X-Plane's GPU shows its address.
pub fn pane_names(units: &[GpuAdapter], machine: &[GpuAdapter], max_chars: usize) -> Vec<String> {
    let models: Vec<String> = units.iter().map(GpuAdapter::pane_name).collect();
    let machine: Vec<(String, &GpuAdapter)> = machine
        .iter()
        .filter(|a| is_real_gpu(a.kind))
        .map(|a| (a.pane_name(), a))
        .collect();
    let suffix = |i: usize| -> String {
        let model = &models[i];
        let in_machine = machine.iter().filter(|(m, _)| m == model).count();
        let in_units = models.iter().filter(|m| *m == model).count();
        if in_machine < 2 && in_units < 2 {
            return String::new();
        }
        let pci_bus = &units[i].pci_bus;
        if pci_bus.is_empty() {
            let unaddressed: Vec<usize> = (0..units.len())
                .filter(|&j| models[j] == *model && units[j].pci_bus.is_empty())
                .collect();
            return match unaddressed.iter().position(|&j| j == i) {
                Some(n) if unaddressed.len() > 1 => format!("#{}", n + 1),
                _ => String::new(),
            };
        }
        let (bus_device, function) = pci_parts(pci_bus);
        let shares_bus_device = machine
            .iter()
            .map(|(m, a)| (m, *a))
            .chain(models.iter().zip(units))
            .any(|(m, a)| {
                m == model && a.pci_bus != *pci_bus && pci_parts(&a.pci_bus).0 == bus_device
            });
        match function {
            Some(f) if f != "0" || shares_bus_device => format!("{bus_device}.{f}"),
            _ => bus_device.to_string(),
        }
    };
    let mut names: Vec<String> = (0..units.len())
        .map(|i| fit_pane_name(&models[i], &suffix(i), max_chars))
        .collect();
    let alike: Vec<usize> = (0..names.len())
        .filter(|&i| (0..names.len()).any(|j| j != i && names[j] == names[i]))
        .collect();
    for i in alike {
        names[i] = fit_pane_name(&models[i], &format!("#{}", i + 1), max_chars);
    }
    names
}

/// A PCI address's `bus:device`, without the domain, and its function.
fn pci_parts(pci_bus: &str) -> (&str, Option<&str>) {
    let (address, function) = match pci_bus.rsplit_once('.') {
        Some((address, function)) => (address, Some(function)),
        None => (pci_bus, None),
    };
    let bus_device = match address.split_once(':') {
        Some((_, rest)) if rest.contains(':') => rest,
        _ => address,
    };
    (bus_device, function)
}

/// `model` and `suffix` in `max_chars`: the model cut, with `…`, so the
/// suffix is whole.
fn fit_pane_name(model: &str, suffix: &str, max_chars: usize) -> String {
    let tail = if suffix.is_empty() {
        String::new()
    } else {
        format!(" {suffix}")
    };
    let whole = format!("{model}{tail}");
    if whole.chars().count() <= max_chars {
        return whole;
    }
    let room = max_chars.saturating_sub(tail.chars().count() + 1);
    let cut: String = model.chars().take(room).collect();
    let cut = cut.trim_end();
    if cut.is_empty() {
        // No room for the model: what tells it apart, as much as fits.
        let skip = suffix.chars().count().saturating_sub(max_chars);
        return suffix.chars().skip(skip).collect();
    }
    format!("{cut}…{tail}")
}

/// `gpu.devices`' value for every GPU but X-Plane's (#487).
pub const GPU_DEVICES_AUTO: &str = "auto";

/// `gpu.devices` (#487): the GPUs XEarthLayer encodes on with
/// `texture.compressor = gpu` or `auto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuDevices {
    /// Every GPU except the one X-Plane renders with.
    Auto,
    /// These selectors, in order: `integrated`, `discrete`, a `pci:`
    /// address, or part of an adapter's name.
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
        check_gpu_selector(entry)?;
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

/// The GPU X-Plane renders with (#487), which XEarthLayer leaves alone: the
/// set of adapters `gpu.xplane_device` could mean, never a guess at one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XplaneGpu {
    /// One adapter: the only one the setting selects, or, `assumed`, the
    /// only one of the kind X-Plane's GPU is taken to be.
    Known { index: usize, assumed: bool },
    /// Several adapters, any of which may be X-Plane's, in the adapters'
    /// order: those a setting matches (a keyword with several adapters of
    /// its kind, a name part several names contain, a name several
    /// adapters share), or, `assumed`, several of the kind X-Plane's GPU is
    /// taken to be.
    OneOf { indices: Vec<usize>, assumed: bool },
    /// None it could be: no adapter but software rasterisers.
    NotFound,
}

impl XplaneGpu {
    /// The set `indices` is: one adapter `Known`, several `OneOf`, none
    /// `NotFound`.
    fn of(indices: Vec<usize>, assumed: bool) -> Self {
        match indices.as_slice() {
            [] => Self::NotFound,
            [index] => Self::Known {
                index: *index,
                assumed,
            },
            _ => Self::OneOf { indices, assumed },
        }
    }

    /// Every adapter that is, or may be, X-Plane's.
    pub fn indices(&self) -> &[usize] {
        match self {
            Self::Known { index, .. } => std::slice::from_ref(index),
            Self::OneOf { indices, .. } => indices,
            Self::NotFound => &[],
        }
    }

    /// Whether the set was assumed rather than matched by
    /// `gpu.xplane_device`: the setting empty or matching no GPU. `NotFound`
    /// is assumed, as no setting gives it.
    pub fn is_assumed(&self) -> bool {
        !matches!(
            self,
            Self::Known { assumed: false, .. } | Self::OneOf { assumed: false, .. }
        )
    }

    /// Whether adapter `index` is, or may be, X-Plane's.
    pub fn may_be(&self, index: usize) -> bool {
        self.indices().contains(&index)
    }

    /// The GPU `texture.compressor = gpu` encodes on when `gpu.devices`
    /// leaves no other: X-Plane's, or the first that may be (0.5.1's
    /// `discrete` took the first).
    pub fn fallback(&self) -> Option<usize> {
        self.indices().first().copied()
    }

    /// The adapters in the set, by [`GpuAdapter::distinct_name`], joined.
    pub fn names(&self, adapters: &[GpuAdapter]) -> String {
        self.indices()
            .iter()
            .map(|&i| {
                adapters
                    .get(i)
                    .map_or_else(|| format!("adapter {i}"), |a| a.distinct_name(adapters))
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// X-Plane's GPU for the startup line.
    pub fn describe(&self, adapters: &[GpuAdapter]) -> String {
        match self {
            Self::Known { assumed: true, .. } => format!("{} (assumed)", self.names(adapters)),
            Self::Known { .. } => self.names(adapters),
            Self::OneOf { assumed: true, .. } => {
                format!("one of {} (assumed)", self.names(adapters))
            }
            Self::OneOf { .. } => format!("one of {}", self.names(adapters)),
            Self::NotFound => "no GPU found".to_string(),
        }
    }
}

/// Whether an adapter of `kind` renders or encodes: anything but a software
/// rasteriser posing as a GPU.
fn is_real_gpu(kind: GpuKind) -> bool {
    !matches!(kind, GpuKind::Cpu)
}

/// The GPU X-Plane renders with (#487): every real GPU `xplane_device`
/// matches ([`matching_adapters`]; never a software rasteriser); left
/// empty, or matching none (the policy warns), assumed: the discrete GPUs,
/// else the integrated GPUs, else every real adapter. Assuming the whole
/// set rather than one of it keeps `auto` off every GPU that may be
/// X-Plane's, a lone virtual GPU included.
pub fn xplane_gpu(adapters: &[GpuAdapter], xplane_device: &str) -> XplaneGpu {
    let setting = xplane_device.trim();
    if !setting.is_empty() {
        // X-Plane never renders on a software rasteriser: a setting that
        // matches only one matches no GPU.
        let mut named = matching_adapters(adapters, setting);
        named.retain(|&i| is_real_gpu(adapters[i].kind));
        if !named.is_empty() {
            return XplaneGpu::of(named, false);
        }
    }
    let where_kind = |keep: &dyn Fn(GpuKind) -> bool| -> Vec<usize> {
        (0..adapters.len())
            .filter(|&i| keep(adapters[i].kind))
            .collect()
    };
    let assumed = [
        where_kind(&|k: GpuKind| k == GpuKind::Discrete),
        where_kind(&|k: GpuKind| k == GpuKind::Integrated),
        where_kind(&is_real_gpu),
    ]
    .into_iter()
    .find(|set| !set.is_empty())
    .unwrap_or_default();
    XplaneGpu::of(assumed, true)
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
/// never a software rasteriser. In a list a `pci:` address or a name
/// selects what [`matching_adapters`] gives: of several, the first that is
/// not, and may not be, X-Plane's, so only an explicit name (one only
/// X-Plane's GPU has, or its address) or a selector every match of which
/// may be X-Plane's selects X-Plane's GPU (the policy warns); `integrated`
/// or `discrete` the first GPU of that kind that is not, and may not be,
/// X-Plane's.
///
/// # Errors
///
/// Two entries that select one adapter.
pub fn resolve_gpus(
    adapters: &[GpuAdapter],
    devices: &GpuDevices,
    xplane: &XplaneGpu,
) -> Result<GpuResolution, GpuSelectError> {
    let usable = |i: usize| is_real_gpu(adapters[i].kind) && !xplane.may_be(i);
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
            // Only an explicit name puts XEarthLayer on X-Plane's GPU: a
            // selector several adapters match takes one that is not, and
            // may not be, X-Plane's, and X-Plane's only when every match
            // may be.
            None => {
                let matches = matching_adapters(adapters, selector);
                matches
                    .iter()
                    .copied()
                    .find(|&i| !xplane.may_be(i))
                    .or_else(|| matches.first().copied())
            }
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
            pci_bus: String::new(),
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
            (
                "Intel(R) Arc(tm) A770 Graphics (DG2)",
                "Intel Arc A770 Graphics",
            ),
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
            pci_bus: String::new(),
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
            // Two of one model on their PCI addresses (#487)
            twin_4090s(),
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
        assert_eq!(
            unknown,
            XplaneGpu::OneOf {
                indices: vec![0, 2],
                assumed: true
            }
        );
        assert!(unknown.may_be(0) && unknown.may_be(2));
        assert!(!unknown.may_be(1));
        assert_eq!(unknown.fallback(), Some(0));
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
            resolve_gpus(&host, &GpuDevices::Auto, &x).unwrap().found,
            vec![0]
        );
        let named = xplane_gpu(&host, "Radeon");
        assert_eq!(
            resolve_gpus(&host, &GpuDevices::Auto, &named)
                .unwrap()
                .found,
            vec![1]
        );
        let mut with_llvmpipe = host.clone();
        with_llvmpipe.push(adapter("llvmpipe (LLVM 17)", GpuKind::Cpu));
        assert_eq!(
            resolve_gpus(&with_llvmpipe, &GpuDevices::Auto, &x)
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
            resolve_gpus(&two_discrete, &GpuDevices::Auto, &unknown)
                .unwrap()
                .found,
            vec![1]
        );
        let told = xplane_gpu(&two_discrete, "RTX 5090");
        assert_eq!(
            resolve_gpus(&two_discrete, &GpuDevices::Auto, &told)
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
        let both = resolve_gpus(&host, &list(&["discrete", "integrated"]), &x).unwrap();
        assert_eq!(both.found, vec![0]);
        assert_eq!(
            both.skipped,
            vec!["discrete"],
            "only X-Plane's GPU is discrete"
        );
        let named = resolve_gpus(&host, &list(&["RTX 5070", "Tesla"]), &x).unwrap();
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
            resolve_gpus(&lone, &list(&["integrated"]), &xplane_gpu(&lone, "")).unwrap();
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
        let error = resolve_gpus(&host, &list(&["RTX", "NVIDIA"]), &x).unwrap_err();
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
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), &unknown).unwrap();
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
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), &told).unwrap();
        assert_eq!(resolution.found, vec![2]);
        assert!(resolution.skipped.is_empty() && resolution.missing.is_empty());
        let told = xplane_gpu(&two_discrete, "RTX 4090");
        let resolution = resolve_gpus(&two_discrete, &list(&["discrete"]), &told).unwrap();
        assert_eq!(resolution.found, vec![0]);
    }

    /// Two integrated GPUs and no discrete one: either may be X-Plane's, so
    /// `integrated` is skipped until `xplane_device` names one, then selects
    /// the other (#487).
    #[test]
    fn integrated_selects_the_integrated_gpu_x_plane_does_not_render_with() {
        let two_integrated = [
            adapter("Intel UHD Graphics 770", GpuKind::Integrated),
            adapter("AMD Radeon 780M", GpuKind::Integrated),
        ];
        let unknown = xplane_gpu(&two_integrated, "");
        let resolution = resolve_gpus(&two_integrated, &list(&["integrated"]), &unknown).unwrap();
        assert!(resolution.found.is_empty(), "{resolution:?}");
        assert_eq!(resolution.skipped, vec!["integrated"]);
        let told = xplane_gpu(&two_integrated, "Intel");
        let resolution = resolve_gpus(&two_integrated, &list(&["integrated"]), &told).unwrap();
        assert_eq!(resolution.found, vec![1]);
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

    fn at(name: &str, kind: GpuKind, pci_bus: &str) -> GpuAdapter {
        GpuAdapter {
            pci_bus: pci_bus.to_string(),
            ..adapter(name, kind)
        }
    }

    /// Two RTX 4090s on their PCI addresses, and an integrated GPU.
    fn twin_4090s() -> Vec<GpuAdapter> {
        vec![
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:02:00.0"),
            at("AMD Radeon Graphics", GpuKind::Integrated, "0000:7c:00.0"),
        ]
    }

    /// Names short enough for the Processors pane and readable: no vendor
    /// prefix, and an APU named after its CPU shown as its integrated GPU
    /// (final review), from names drivers report.
    #[test]
    fn the_pane_names_a_gpu_by_its_model() {
        for (reported, kind, shown) in [
            ("NVIDIA GeForce RTX 5090", GpuKind::Discrete, "RTX 5090"),
            (
                "NVIDIA GeForce RTX 4070 Ti",
                GpuKind::Discrete,
                "RTX 4070 Ti",
            ),
            ("AMD Radeon RX 7900 XTX", GpuKind::Discrete, "RX 7900 XTX"),
            (
                "AMD Radeon RX 7900 XTX (RADV NAVI31)",
                GpuKind::Discrete,
                "RX 7900 XTX",
            ),
            ("AMD Ryzen 9 9950X3D", GpuKind::Integrated, "Radeon iGPU"),
            (
                "AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)",
                GpuKind::Integrated,
                "Radeon iGPU",
            ),
            ("AMD Radeon Graphics", GpuKind::Integrated, "Radeon iGPU"),
            (
                "AMD Radeon 890M (RADV STRIX1)",
                GpuKind::Integrated,
                "Radeon 890M",
            ),
            (
                "Intel(R) UHD Graphics 770 (ADL-S GT1)",
                GpuKind::Integrated,
                "UHD 770",
            ),
            (
                "Intel(R) Core(TM) Ultra 7 155H",
                GpuKind::Integrated,
                "Intel iGPU",
            ),
            ("Intel® Arc™ A770 Graphics", GpuKind::Discrete, "Arc A770"),
            (
                "Intel(R) Arc(tm) A770 Graphics (DG2)",
                GpuKind::Discrete,
                "Arc A770",
            ),
            (
                "Intel(R) Graphics (RPL-S)",
                GpuKind::Integrated,
                "Intel iGPU",
            ),
            ("Apple M2 Max", GpuKind::Integrated, "Apple M2 Max"),
            ("llvmpipe (LLVM 17.0.6, 256 bits)", GpuKind::Cpu, "llvmpipe"),
        ] {
            assert_eq!(adapter(reported, kind).pane_name(), shown, "{reported}");
        }
    }

    /// The pane's names on a machine whose adapters are also the units.
    fn shown(units: &[GpuAdapter]) -> Vec<String> {
        pane_names(units, units, PANE_NAME_CHARS)
    }

    /// Two GPUs of one model are told apart by `bus:device` on the pane, or
    /// by number without an address; others keep their names.
    #[test]
    fn the_pane_tells_two_gpus_of_one_model_apart() {
        assert_eq!(
            shown(&twin_4090s()),
            vec!["RTX 4090 01:00", "RTX 4090 02:00", "Radeon iGPU"]
        );
        let unaddressed = [
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        assert_eq!(shown(&unaddressed), vec!["RTX 4090 #1", "RTX 4090 #2"]);
        let apu_and_5090 = [
            at(
                "AMD Ryzen 9 9950X3D 16-Core Processor (RADV RAPHAEL_MENDOCINO)",
                GpuKind::Integrated,
                "0000:7c:00.0",
            ),
            at("NVIDIA GeForce RTX 5090", GpuKind::Discrete, "0000:01:00.0"),
        ];
        assert_eq!(shown(&apu_and_5090), vec!["Radeon iGPU", "RTX 5090"]);
        let arc_and_igpu = [
            adapter("Intel® Arc™ A770 Graphics", GpuKind::Discrete),
            adapter("Intel(R) UHD Graphics 770 (ADL-S GT1)", GpuKind::Integrated),
        ];
        assert_eq!(shown(&arc_and_igpu), vec!["Arc A770", "UHD 770"]);
    }

    /// The PCI function is shown only when it is not 0 or when two GPUs
    /// share a bus and device (Ruling 43).
    #[test]
    fn the_pane_shows_the_function_only_when_it_says_something() {
        let functions = [
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.0"),
            at("NVIDIA GeForce RTX 4090", GpuKind::Discrete, "0000:01:00.1"),
            at("NVIDIA GeForce RTX 5090", GpuKind::Discrete, "0000:03:00.1"),
            at("NVIDIA GeForce RTX 5090", GpuKind::Discrete, "0000:04:00.0"),
        ];
        assert_eq!(
            shown(&functions),
            vec![
                "RTX 4090 01:00.0",
                "RTX 4090 01:00.1",
                "RTX 5090 03:00.1",
                "RTX 5090 04:00"
            ]
        );
    }

    /// A long model is cut, never what tells two GPUs apart (Ruling 43):
    /// twins of long names stay distinct within the pane's width, with and
    /// without addresses. Catches: the suffix cut off by the width.
    #[test]
    fn long_twins_keep_what_tells_them_apart() {
        for name in [
            "NVIDIA GeForce RTX 4070 Ti SUPER",
            "AMD Radeon PRO W7900",
            "NVIDIA RTX 6000 Ada Generation",
            "RTX 4080 SUPER",
        ] {
            let addressed = [
                at(name, GpuKind::Discrete, "0000:01:00.0"),
                at(name, GpuKind::Discrete, "0000:02:00.0"),
            ];
            let names = shown(&addressed);
            assert!(names[0].ends_with(" 01:00"), "{names:?}");
            assert!(names[1].ends_with(" 02:00"), "{names:?}");
            let unaddressed = [
                adapter(name, GpuKind::Discrete),
                adapter(name, GpuKind::Discrete),
            ];
            let names = shown(&unaddressed);
            assert!(names[0].ends_with(" #1"), "{names:?}");
            assert!(names[1].ends_with(" #2"), "{names:?}");
        }
        assert_eq!(
            shown(&[
                at(
                    "NVIDIA GeForce RTX 4070 Ti SUPER",
                    GpuKind::Discrete,
                    "0000:01:00.0"
                ),
                at(
                    "NVIDIA GeForce RTX 4070 Ti SUPER",
                    GpuKind::Discrete,
                    "0000:02:00.0"
                ),
            ]),
            vec!["RTX 4070… 01:00", "RTX 4070… 02:00"]
        );
        assert_eq!(
            shown(&[adapter("NVIDIA RTX 6000 Ada Generation", GpuKind::Discrete)]),
            vec!["RTX 6000 Ada Ge…"]
        );
    }

    /// X-Plane on one RTX 4090 and XEarthLayer on the other: the unit is
    /// shown with its address, as the startup line names it (Ruling 43).
    /// Catches: names told apart among the units alone.
    #[test]
    fn a_twin_of_x_planes_gpu_is_shown_with_its_address() {
        let machine = twin_4090s();
        assert_eq!(
            pane_names(&machine[1..2], &machine, PANE_NAME_CHARS),
            vec!["RTX 4090 02:00"]
        );
        let llvmpipe = adapter("llvmpipe (LLVM 17.0.6, 256 bits)", GpuKind::Cpu);
        assert_eq!(
            pane_names(
                &machine[2..3],
                &[machine[2].clone(), llvmpipe],
                PANE_NAME_CHARS
            ),
            vec!["Radeon iGPU"],
            "a software rasteriser is not a GPU to tell apart"
        );
    }

    /// Never two equal names, and never wider than the pane, over machines
    /// of every shape here (Ruling 43).
    #[test]
    fn the_pane_never_shows_two_equal_names() {
        let long = |pci: &str| at("NVIDIA GeForce RTX 4070 Ti SUPER", GpuKind::Discrete, pci);
        let machines: Vec<Vec<GpuAdapter>> = vec![
            twin_4090s(),
            vec![long("0000:01:00.0"), long("0000:02:00.0"), long("")],
            vec![long(""), long(""), long("")],
            vec![long("0000:01:00.0"), long("0000:01:00.0")],
            vec![
                at(
                    "NVIDIA RTX 6000 Ada Generation",
                    GpuKind::Discrete,
                    "0000:01:00.0",
                ),
                at(
                    "NVIDIA RTX 6000 Ada Generation X",
                    GpuKind::Discrete,
                    "0000:02:00.0",
                ),
                at("NVIDIA RTX 6000 Ada Generation Y", GpuKind::Discrete, ""),
            ],
            vec![
                at("AMD Radeon PRO W7900", GpuKind::Discrete, "0000:03:00.0"),
                at("AMD Radeon PRO W7900", GpuKind::Discrete, "0000:83:00.0"),
                at("RTX 4080 SUPER", GpuKind::Discrete, "0000:01:00.0"),
                at("RTX 4080 SUPER", GpuKind::Discrete, ""),
            ],
        ];
        for machine in &machines {
            for width in [PANE_NAME_CHARS, 11, 20] {
                let names = pane_names(machine, machine, width);
                for (i, name) in names.iter().enumerate() {
                    assert!(name.chars().count() <= width, "{name:?} at {width}");
                    assert!(
                        !names[..i].contains(name),
                        "{name:?} twice at {width}: {names:?}"
                    );
                }
            }
        }
    }

    /// X-Plane's GPU is every adapter the setting could mean (#487): a
    /// keyword with several adapters of its kind, a name part several names
    /// contain, and a name several adapters share each mean all of them; a
    /// setting that selects one adapter names it. Catches: a first-match
    /// guess where the setting cannot tell.
    #[test]
    fn x_planes_gpu_is_every_adapter_the_setting_could_mean() {
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let several = XplaneGpu::OneOf {
            indices: vec![0, 2],
            assumed: false,
        };
        assert_eq!(xplane_gpu(&two_discrete, "discrete"), several);
        assert_eq!(xplane_gpu(&two_discrete, "RTX"), several);
        assert_eq!(
            xplane_gpu(&two_discrete, "integrated"),
            XplaneGpu::Known {
                index: 1,
                assumed: false
            }
        );
        assert_eq!(
            xplane_gpu(&two_discrete, "rtx 4090"),
            XplaneGpu::Known {
                index: 2,
                assumed: false
            }
        );
        assert_eq!(
            xplane_gpu(&twin_4090s(), "NVIDIA GeForce RTX 4090"),
            XplaneGpu::OneOf {
                indices: vec![0, 1],
                assumed: false
            },
            "a name two adapters share"
        );
        assert!(several.may_be(0) && several.may_be(2) && !several.may_be(1));
        assert_eq!(several.fallback(), Some(0));
        assert_eq!(several.indices(), &[0, 2]);
        let auto = resolve_gpus(&two_discrete, &GpuDevices::Auto, &several).unwrap();
        assert_eq!(
            auto.found,
            vec![1],
            "auto leaves out every adapter in the set"
        );
        let named = resolve_gpus(&two_discrete, &list(&["RTX 4090"]), &several).unwrap();
        assert_eq!(named.found, vec![2], "naming one of them still selects it");
    }

    /// Left empty, or naming no GPU, X-Plane's GPU is assumed: the discrete
    /// GPUs, else the integrated ones, else every real adapter, so a lone
    /// virtual GPU is X-Plane's and `auto` never takes it unnamed (#487).
    #[test]
    fn x_planes_gpu_is_assumed_by_kind_and_a_lone_virtual_gpu_is_never_taken_unnamed() {
        let assumed = |adapters: &[GpuAdapter]| xplane_gpu(adapters, "");
        assert_eq!(
            assumed(&igpu_and_dgpu()),
            XplaneGpu::Known {
                index: 1,
                assumed: true
            }
        );
        assert_eq!(
            xplane_gpu(&igpu_and_dgpu(), "Tesla"),
            XplaneGpu::Known {
                index: 1,
                assumed: true
            },
            "a setting that names no GPU falls back on the assumption"
        );
        let two_integrated = [
            adapter("Intel UHD Graphics 770", GpuKind::Integrated),
            adapter("AMD Radeon 780M", GpuKind::Integrated),
        ];
        assert_eq!(
            assumed(&two_integrated),
            XplaneGpu::OneOf {
                indices: vec![0, 1],
                assumed: true
            }
        );
        let lone_virtual = [
            adapter("Virtual GPU", GpuKind::Virtual),
            adapter("llvmpipe (LLVM 17)", GpuKind::Cpu),
        ];
        let x = assumed(&lone_virtual);
        assert_eq!(
            x,
            XplaneGpu::Known {
                index: 0,
                assumed: true
            }
        );
        assert!(
            resolve_gpus(&lone_virtual, &GpuDevices::Auto, &x)
                .unwrap()
                .found
                .is_empty(),
            "auto never takes a lone virtual GPU unnamed"
        );
        assert_eq!(
            resolve_gpus(&lone_virtual, &list(&["Virtual GPU"]), &x)
                .unwrap()
                .found,
            vec![0],
            "named, it is selected (the policy warns)"
        );
        assert_eq!(
            xplane_gpu(&[adapter("llvmpipe", GpuKind::Cpu)], ""),
            XplaneGpu::NotFound
        );
    }

    /// `pci:` names an adapter by the address its driver reports, with the
    /// domain or as `lspci` prints it, in any case; one that matches no
    /// adapter is treated as a name that matches none (#487).
    #[test]
    fn a_pci_selector_names_one_of_two_identical_gpus() {
        let twins = twin_4090s();
        for selector in [
            "pci:0000:02:00.0",
            "pci:02:00.0",
            "PCI:02:00.0",
            " pci:0000:02:00.0 ",
        ] {
            assert_eq!(matching_adapters(&twins, selector), vec![1], "{selector}");
            assert_eq!(
                xplane_gpu(&twins, selector),
                XplaneGpu::Known {
                    index: 1,
                    assumed: false
                },
                "{selector}"
            );
        }
        let x = xplane_gpu(&twins, "pci:0000:02:00.0");
        assert_eq!(
            resolve_gpus(&twins, &GpuDevices::Auto, &x).unwrap().found,
            vec![0, 2],
            "the other 4090 and the integrated GPU"
        );
        assert_eq!(
            resolve_gpus(&twins, &list(&["pci:01:00.0"]), &x)
                .unwrap()
                .found,
            vec![0]
        );
        let nowhere = resolve_gpus(&twins, &list(&["pci:0000:09:00.0"]), &x).unwrap();
        assert_eq!(nowhere.missing, vec!["pci:0000:09:00.0"]);
        assert_eq!(
            xplane_gpu(&twins, "pci:0000:09:00.0"),
            XplaneGpu::OneOf {
                indices: vec![0, 1],
                assumed: true
            },
            "matching nothing, the assumption stands in"
        );
        let unaddressed = [adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete)];
        assert!(
            matching_adapters(&unaddressed, "pci:0000:01:00.0").is_empty(),
            "an adapter without an address matches no pci: selector"
        );
    }

    /// A `pci:` selector must be an address; every other selector passes
    /// (#487). The message shows both forms.
    #[test]
    fn pci_selectors_are_checked() {
        for ok in [
            "pci:0000:01:00.0",
            "pci:01:00.0",
            "PCI:0000:0A:1f.7",
            "pci:10000:e1:00.0",
            "RTX 4090",
            "discrete",
            "",
        ] {
            assert!(check_gpu_selector(ok).is_ok(), "{ok}");
        }
        for bad in [
            "pci:",
            "pci:01:00",
            "pci:0000:01:00",
            "pci:zz:00.0",
            "pci:01:00.8",
            "pci:0000:001:00.0",
            "pci:01:00.0.0",
        ] {
            let error = check_gpu_selector(bad).unwrap_err();
            assert!(
                error.contains("pci:0000:01:00.0") && error.contains("pci:01:00.0"),
                "{bad}: {error}"
            );
        }
        assert!(parse_gpu_devices("integrated, pci:01:00").is_err());
        assert!(parse_gpu_devices("integrated, pci:01:00.0").is_ok());
    }

    /// A name another adapter shares, or one the file cannot hold, is
    /// written by address when the driver gives one (#487).
    #[test]
    fn a_shared_name_is_written_by_address() {
        let twins = twin_4090s();
        assert_eq!(twins[0].config_value(&twins), "pci:0000:01:00.0");
        assert_eq!(twins[1].config_value(&twins), "pci:0000:02:00.0");
        assert_eq!(twins[2].config_value(&twins), "integrated");
        let unaddressed = [
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        assert_eq!(
            unaddressed[0].config_value(&unaddressed),
            "NVIDIA GeForce RTX 4090",
            "no address: the name, which cannot tell them apart"
        );
        let comma = [
            at("Odd GPU, rev 2", GpuKind::Discrete, "0000:03:00.0"),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        assert_eq!(comma[0].config_value(&comma), "pci:0000:03:00.0");
    }

    /// One card seen by two Vulkan drivers (amdvlk and RADV) is one adapter,
    /// the first enumerated; identical cards on their own addresses, and
    /// adapters with no address, are kept as reported (#487).
    #[test]
    fn one_card_seen_by_two_drivers_is_one_adapter() {
        let card = |vendor, device, pci_bus: &str| CardId {
            vendor,
            device,
            pci_bus: pci_bus.to_string(),
        };
        let navi31 = card(0x1002, 0x744c, "0000:03:00.0");
        assert_eq!(
            one_adapter_per_card(&[navi31.clone(), card(0x10de, 0x2684, "0000:01:00.0"), navi31]),
            vec![0, 1]
        );
        assert_eq!(
            one_adapter_per_card(&[
                card(0x10de, 0x2684, "0000:01:00.0"),
                card(0x10de, 0x2684, "0000:02:00.0")
            ]),
            vec![0, 1],
            "two cards of one model"
        );
        assert_eq!(
            one_adapter_per_card(&[card(0x10de, 0x2684, ""), card(0x10de, 0x2684, "")]),
            vec![0, 1],
            "no address: kept as reported"
        );
    }

    /// The address tells two adapters of one name apart, and is listed with
    /// every adapter that has one (#487).
    #[test]
    fn the_address_tells_two_adapters_of_one_name_apart() {
        let twins = twin_4090s();
        assert_eq!(
            twins[0].distinct_name(&twins),
            "NVIDIA GeForce RTX 4090 (0000:01:00.0)"
        );
        assert_eq!(twins[2].distinct_name(&twins), "AMD Radeon Graphics");
        assert_eq!(
            twins[0].to_string(),
            "NVIDIA GeForce RTX 4090 (Discrete, vulkan, pci 0000:01:00.0)"
        );
        assert_eq!(
            xplane_gpu(&twins, "").describe(&twins),
            "one of NVIDIA GeForce RTX 4090 (0000:01:00.0), NVIDIA GeForce RTX 4090 \
             (0000:02:00.0) (assumed)"
        );
        assert_eq!(
            XplaneGpu::Known {
                index: 7,
                assumed: false
            }
            .describe(&twins),
            "adapter 7",
            "an index the adapters do not hold is named, not a panic"
        );
    }

    /// In a list, a selector several adapters match takes the first that is
    /// not, and may not be, X-Plane's: only an explicit name (one only it
    /// has, or its `pci:` address) puts XEarthLayer on X-Plane's GPU, and a
    /// shared selector does only when every match may be X-Plane's (#487).
    /// Catches: the first match taken when it is X-Plane's and another is
    /// free.
    #[test]
    fn a_shared_name_in_a_list_takes_a_gpu_x_plane_does_not_render_with() {
        let twins = twin_4090s();
        let x = xplane_gpu(&twins, "pci:0000:01:00.0");
        let shared = resolve_gpus(&twins, &list(&["NVIDIA GeForce RTX 4090"]), &x).unwrap();
        assert_eq!(
            shared.found,
            vec![1],
            "the twin X-Plane does not render with"
        );
        let explicit = resolve_gpus(&twins, &list(&["pci:0000:01:00.0"]), &x).unwrap();
        assert_eq!(
            explicit.found,
            vec![0],
            "named by address, X-Plane's is taken"
        );
        let two_discrete = [
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ];
        let told = xplane_gpu(&two_discrete, "RTX 5090");
        assert_eq!(
            resolve_gpus(&two_discrete, &list(&["NVIDIA"]), &told)
                .unwrap()
                .found,
            vec![2]
        );
        assert_eq!(
            resolve_gpus(&two_discrete, &list(&["RTX 5090"]), &told)
                .unwrap()
                .found,
            vec![0],
            "a name only X-Plane's GPU has still selects it"
        );
        let unknown = xplane_gpu(&two_discrete, "");
        assert_eq!(
            resolve_gpus(&two_discrete, &list(&["NVIDIA"]), &unknown)
                .unwrap()
                .found,
            vec![0],
            "every match may be X-Plane's: the first, as 0.5.1 chose"
        );
    }

    /// A `pci:` domain is read by value: `00000` is domain 0, as wgpu writes
    /// it `0000` (#487).
    #[test]
    fn a_pci_domain_is_read_by_value() {
        let twins = twin_4090s();
        for selector in ["pci:00000:02:00.0", "pci:0:2:0.0", "pci:000000000:02:00.0"] {
            let expected: Vec<usize> = if selector == "pci:000000000:02:00.0" {
                Vec::new()
            } else {
                vec![1]
            };
            assert_eq!(matching_adapters(&twins, selector), expected, "{selector}");
        }
        assert!(
            check_gpu_selector("pci:000000000:02:00.0").is_err(),
            "nine domain digits"
        );
    }

    /// X-Plane never renders on a software rasteriser: a setting that
    /// matches only one is a setting that matches no GPU, and the
    /// assumption stands in (#487).
    #[test]
    fn an_xplane_device_matching_only_a_software_rasteriser_matches_no_gpu() {
        let mut host = igpu_and_dgpu();
        host.push(adapter("llvmpipe (LLVM 17)", GpuKind::Cpu));
        let x = xplane_gpu(&host, "llvmpipe");
        assert_eq!(
            x,
            XplaneGpu::Known {
                index: 1,
                assumed: true
            }
        );
        assert!(x.is_assumed());
        assert!(!xplane_gpu(&host, "Radeon").is_assumed());
    }

    /// An empty selector matches no adapter (#487): it names nothing.
    #[test]
    fn an_empty_selector_matches_nothing() {
        let twins = twin_4090s();
        for selector in ["", "   "] {
            assert!(
                matching_adapters(&twins, selector).is_empty(),
                "{selector:?}"
            );
            assert_eq!(select_adapter(&twins, selector), None, "{selector:?}");
        }
    }
}
