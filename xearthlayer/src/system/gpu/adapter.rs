//! GPU adapters as XEarthLayer describes them, and their names: the
//! startup line's, the Processors pane's and the `gpu.devices` entry that
//! selects one again (#487).

use std::fmt;

use super::selector::PCI_SELECTOR_PREFIX;

/// A GPU adapter classification, mirroring `wgpu::DeviceType` but without
/// leaking the wgpu type into our public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuKind {
    /// Discrete GPU: typically high-performance, with dedicated VRAM.
    Discrete,
    /// Integrated GPU: typically lower power, sharing system memory.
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

    /// Whether an adapter of this kind renders or encodes: anything but a
    /// software rasteriser posing as a GPU. The one statement of it: X-Plane's
    /// GPU, `gpu.devices`, the Processors pane and the GPU question all ask
    /// it here.
    pub fn is_real_gpu(self) -> bool {
        !matches!(self, GpuKind::Cpu)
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

    pub(super) fn from_info(info: &wgpu::AdapterInfo) -> Self {
        Self {
            name: info.name.clone(),
            kind: gpu_kind_from(info.device_type),
            backend: format!("{:?}", info.backend).to_lowercase(),
            pci_bus: info.device_pci_bus_id.to_ascii_lowercase(),
        }
    }

    /// The `gpu.devices` or `gpu.xplane_device` entry that selects this
    /// adapter again (the first of
    /// [`matching_adapters`](super::selector::matching_adapters)).
    ///
    /// The kind keyword (`integrated`, `discrete`) when its kind is unique
    /// in `all_adapters`: stable across driver updates and readable. Else
    /// its name, unless another adapter shares that name (ignoring case) or
    /// the name holds a comma, which a list cannot carry: then its `pci:`
    /// address when the driver reports one (#487). With neither, the name,
    /// which selects the first of its name; the wizard's read-back drops it.
    ///
    /// The pairing with
    /// [`matching_adapters`](super::selector::matching_adapters) is enforced
    /// by `config_value_and_select_index_round_trip`.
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
        .filter(|a| a.kind.is_real_gpu())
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
    use crate::system::gpu::fixtures::*;
    use crate::system::gpu::{xplane_gpu, XplaneGpu};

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
        // config_value writes the full name, which matching_adapters matches.
        let adapter = named("AMD Radeon 780M (RADV PHOENIX)");
        let _ = adapter.short_name();
        assert_eq!(adapter.name, "AMD Radeon 780M (RADV PHOENIX)");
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
    fn gpu_kind_display_strings() {
        assert_eq!(GpuKind::Discrete.display(), "Discrete");
        assert_eq!(GpuKind::Integrated.display(), "Integrated");
        assert_eq!(GpuKind::Virtual.display(), "Virtual");
        assert_eq!(GpuKind::Cpu.display(), "Software fallback");
        assert_eq!(GpuKind::Other.display(), "Other");
    }

    /// Every kind renders or encodes but a software rasteriser posing as a
    /// GPU: the one statement the planning, the pane and the GPU question
    /// read.
    #[test]
    fn every_kind_but_a_software_rasteriser_is_a_real_gpu() {
        for kind in [
            GpuKind::Discrete,
            GpuKind::Integrated,
            GpuKind::Virtual,
            GpuKind::Other,
        ] {
            assert!(kind.is_real_gpu(), "{kind:?}");
        }
        assert!(!GpuKind::Cpu.is_real_gpu());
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
}
