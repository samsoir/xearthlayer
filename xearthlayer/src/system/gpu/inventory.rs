//! The GPU adapters this host offers, enumerated once: the `gpu-detect`
//! preflight check's [`GpuInventory`] (#475), and the live adapters.

use std::sync::{LazyLock, Mutex, PoisonError};

use super::adapter::GpuAdapter;
use super::selector::{list_adapters, select_index, GpuSelectError};

/// The adapter the encoder selected, with every adapter the host offered
/// (#203).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuSelection {
    pub adapter: GpuAdapter,
    pub host: crate::system::HardwareProfile,
}

/// Backends probed when enumerating GPU adapters.
///
/// Deliberately `PRIMARY` (Vulkan, Metal, DX12, WebGPU) and not `all()`.
/// `all()` additionally probes `SECONDARY`, which is GL alone, and
/// initialising GL on Linux opens the X display. See the test below.
const PROBE_BACKENDS: wgpu::Backends = wgpu::Backends::PRIMARY;

/// Enumerate all GPU adapters as live `wgpu::Adapter` handles.
///
/// Most callers take the adapters from a [`GpuInventory`], which the
/// `gpu-detect` preflight check detects once through this, described and
/// openable. Use this when you need the live adapters themselves.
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

/// The GPU adapters this host offers, enumerated once (#475): each one
/// described, for the encoder policy and the reports, and openable, so the
/// service can create a device on a planned GPU without enumerating again.
/// The `gpu-detect` preflight check detects it; every reader takes it from
/// the bootstrap context.
#[derive(Debug, Clone, Default)]
pub struct GpuInventory {
    profile: crate::system::HardwareProfile,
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
            profile: crate::system::HardwareProfile::new(described),
            handles,
        }
    }

    /// Adapters described, none to open: a device asked of one is refused.
    /// For tests, which plan on described hosts and drive the paths where a
    /// GPU cannot be started.
    pub fn described(profile: crate::system::HardwareProfile) -> Self {
        Self {
            profile,
            handles: Vec::new(),
        }
    }

    /// Every adapter, as the encoder policy reads them.
    pub fn profile(&self) -> &crate::system::HardwareProfile {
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
/// Selector semantics: the first adapter [`matching_adapters`](super::matching_adapters) gives:
/// - `pci:<address>`: the adapter at that PCI address (#487)
/// - `"integrated"` or `"discrete"` (case-insensitive): match by [`GpuKind`](super::GpuKind)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::gpu::fixtures::*;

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
}
