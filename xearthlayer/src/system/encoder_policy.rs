//! Which DDS encoder backend a host should use (#203).
//!
//! The choice used to be a config string plus an inline heuristic in the
//! setup wizard, and nothing stood between `texture.compressor = gpu` and a
//! machine whose only GPU is the one X-Plane renders with. Apple Silicon is
//! the motivating case: one unified GPU shared with the sim's Metal
//! renderer, and no Apple-native BCn encoder to make the contention worth
//! it. A single-GPU PC is the same case with a different driver.
//!
//! [`EncoderPolicy`] is the one place that rule lives: it plans the GPUs
//! `gpu` and `auto` encode on, and warns on each that is, or may be, the
//! GPU X-Plane renders with. It is pure: it takes a [`HardwareProfile`]
//! built from the adapters wgpu already enumerated, so applying it never
//! costs a second enumeration (which can take ~30 s), and it is injected
//! rather than `#[cfg]`-gated, so every platform's behaviour is tested on
//! every platform.

use std::fmt;
use std::str::FromStr;

use super::gpu::{
    parse_gpu_devices, resolve_gpus, xplane_gpu, GpuAdapter, GpuDevices, GpuKind, GpuSelectError,
    XplaneGpu,
};

/// Backend a tile encoder uses: the `texture.compressor` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressorKind {
    /// Pure-Rust block compression, the fallback.
    Software,
    /// Intel ISPC SIMD kernels, the default on every platform.
    Ispc,
    /// wgpu compute shaders on a GPU.
    Gpu,
    /// The CPU and the GPUs `gpu.devices` selects, tile by tile (#475): `auto`.
    Auto,
}

impl CompressorKind {
    /// Every compressor, in the order they are listed: the one list of the
    /// `texture.compressor` values, which the configuration, `config set`
    /// and `run --compressor` all take from here.
    pub const ALL: [CompressorKind; 4] = [
        CompressorKind::Software,
        CompressorKind::Ispc,
        CompressorKind::Gpu,
        CompressorKind::Auto,
    ];

    /// [`ALL`](Self::ALL)'s values as `config.ini` writes them, for what
    /// takes a list of names (`config set`'s check, clap's values).
    pub const NAMES: [&'static str; 4] = {
        let mut names = [""; 4];
        let mut i = 0;
        while i < names.len() {
            names[i] = Self::ALL[i].config_value();
            i += 1;
        }
        names
    };

    /// The `texture.compressor` value that selects this backend.
    pub const fn config_value(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Ispc => "ispc",
            Self::Gpu => "gpu",
            Self::Auto => "auto",
        }
    }

    /// Whether this compressor encodes on compute units (#475), whose GPUs
    /// the `gpu-selection` preflight check plans: `gpu` and `auto`.
    pub fn is_scheduled(self) -> bool {
        matches!(self, Self::Gpu | Self::Auto)
    }

    /// Whether a session with this compressor needs the host's GPU adapters
    /// (#475): `gpu` everywhere, `auto` except on a Mac (`apple`), where it
    /// encodes on the CPU. The `gpu-detect` preflight check enumerates for
    /// `run` exactly then.
    pub fn needs_adapters(self, apple: bool) -> bool {
        match self {
            Self::Gpu => true,
            Self::Auto => !apple,
            Self::Software | Self::Ispc => false,
        }
    }
}

impl fmt::Display for CompressorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.config_value())
    }
}

impl FromStr for CompressorKind {
    type Err = String;

    /// Case-insensitive, as every enumerated setting is.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.config_value().eq_ignore_ascii_case(s.trim()))
            .ok_or_else(|| format!("must be one of: {}", Self::NAMES.join(", ")))
    }
}

/// What the host offers an encoder: every GPU adapter wgpu enumerated.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HardwareProfile {
    pub adapters: Vec<GpuAdapter>,
}

impl HardwareProfile {
    pub fn new(adapters: Vec<GpuAdapter>) -> Self {
        Self { adapters }
    }
}

/// How #203's warning on a GPU that is, or may be, X-Plane's is worded:
/// the remedy that fits the mode, and whether it carries
/// [`XPLANE_GPU_HINT`].
#[derive(Debug, Clone, Copy)]
struct SharedGpuWording {
    /// `auto`, which encodes on X-Plane's GPU only when `gpu.devices`
    /// names it; else `gpu`, the comparison mode.
    auto: bool,
    /// The plan carries the hint on no other line, and this is the first
    /// GPU of the plan that only may be X-Plane's, so this warning does.
    hint: bool,
}

/// #203's warning for encoding on `gpu`, the GPU X-Plane renders with
/// (`known`), or one that may be (#487: several discrete GPUs and no
/// `gpu.xplane_device`), worded as the guess it is, with the remedy for the
/// mode: under `auto`, to take the GPU out of `gpu.devices`; under `gpu`,
/// ISPC or prewarming only. A GPU that may be X-Plane's also says how to
/// tell XEarthLayer which GPU is ([`XPLANE_GPU_HINT`]) when no other line
/// of the plan does.
fn shared_gpu_warning(gpu: &GpuAdapter, known: bool, wording: SharedGpuWording) -> String {
    let whose = if known {
        "the GPU X-Plane renders with: encoding will compete with the simulator for it"
    } else {
        "which may be the GPU X-Plane renders with: if it is, encoding will compete \
         with the simulator for it"
    };
    let remedy = if wording.auto {
        "Take it out of gpu.devices to leave it to X-Plane"
    } else {
        "Set texture.compressor = ispc to encode on the CPU, or keep gpu only for \
         prewarming while X-Plane is closed"
    };
    let end = if !known && wording.hint {
        format!("; {XPLANE_GPU_HINT}")
    } else {
        ".".to_string()
    };
    format!(
        "GPU encoding is on {} ({}), {whose}. {remedy}{end}",
        gpu.name,
        gpu.kind.display().to_lowercase()
    )
}

/// What every warning about an undecided X-Plane GPU ends with (#487).
pub const XPLANE_GPU_HINT: &str =
    "run xearthlayer config gpu, or set gpu.xplane_device, to say which GPU renders X-Plane";

/// One GPU `gpu` or `auto` encodes on (#475).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedGpu {
    /// Its index in the host's adapters.
    pub index: usize,
    /// #203's warning when it is, or may be, the GPU X-Plane renders with.
    pub warning: Option<String>,
}

/// What `gpu` and `auto` encode on (#475, #487): the `gpu-selection`
/// preflight check plans it, and the service builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitPlan {
    /// The GPU X-Plane renders with, found or assumed.
    pub xplane: XplaneGpu,
    /// The GPUs, in `gpu.devices` order.
    pub gpus: Vec<PlannedGpu>,
    /// Why `auto` encodes on the CPU alone, when it does.
    pub note: Option<String>,
    /// What the settings left unclear.
    pub warnings: Vec<String>,
}

impl UnitPlan {
    /// No GPU, nothing to say: the CPU encoders.
    fn none() -> Self {
        Self {
            xplane: XplaneGpu::NotFound,
            gpus: Vec::new(),
            note: None,
            warnings: Vec::new(),
        }
    }

    /// The startup line (#487): X-Plane's GPU, and the GPUs XEarthLayer
    /// encodes on (the CPU alone when there is none).
    pub fn startup_line(&self, hw: &HardwareProfile) -> String {
        let encoding = if self.gpus.is_empty() {
            "the CPU alone".to_string()
        } else {
            self.gpus
                .iter()
                .map(|gpu| hw.adapters[gpu.index].distinct_name(&hw.adapters))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if hw.adapters.is_empty() {
            // No adapter to name: none was found, or none was looked for
            // (`auto` on a Mac encodes on the CPU without enumerating).
            return format!("XEarthLayer encodes on {encoding}");
        }
        format!(
            "X-Plane renders with {}; XEarthLayer encodes on {}",
            self.xplane.describe(&hw.adapters),
            encoding
        )
    }

    /// Every warning the plan carries, in order: what the settings left
    /// unclear, #203's warning on each GPU that is, or may be, X-Plane's,
    /// and why `auto` encodes on the CPU alone. The `gpu-selection` check
    /// reports them; nothing logs them again.
    pub fn all_warnings(&self) -> Vec<String> {
        self.warnings
            .iter()
            .cloned()
            .chain(self.gpus.iter().filter_map(|gpu| gpu.warning.clone()))
            .chain(self.note.clone())
            .collect()
    }
}

/// The one line about X-Plane's GPU, when there is something to say
/// (#487): one cause, one line.
/// - `xplane_device` matches several GPUs: XEarthLayer treats each as
///   X-Plane's (or, under `gpu` with nothing else selected, encodes on the
///   first of them, which #203's warning says may be X-Plane's).
/// - An assumed X-Plane GPU that may be any of several, with `gpu.devices =
///   auto`: XEarthLayer cannot tell which, so `auto` encodes on none of them
///   and `gpu` on the first; prefixed with the setting's no-match when the
///   setting matched nothing.
/// - Otherwise a setting that matches no GPU: the assumption stands in.
///
/// `fallback` is the GPU `gpu` fell back on when nothing else was selected,
/// so the line says where it encodes rather than that it encodes on none.
fn xplane_warning(
    adapters: &[GpuAdapter],
    xplane_device: &str,
    devices: &GpuDevices,
    xplane: &XplaneGpu,
    fallback: Option<&GpuAdapter>,
) -> Option<String> {
    let setting = xplane_device.trim();
    let several = matches!(xplane, XplaneGpu::OneOf { .. });
    if !xplane.is_assumed() {
        let names = xplane.names(adapters);
        return several.then(|| match fallback {
            None => format!(
                "gpu.xplane_device '{setting}' matches {names}, any of which may be \
                 X-Plane's, so XEarthLayer treats each as X-Plane's: {XPLANE_GPU_HINT}"
            ),
            Some(gpu) => format!(
                "gpu.xplane_device '{setting}' matches {names}, any of which may be \
                 X-Plane's, and no other GPU is selected, so gpu encodes on the first of \
                 them, {}: {XPLANE_GPU_HINT}",
                gpu.name
            ),
        });
    }
    if several && *devices == GpuDevices::Auto {
        let names = xplane.names(adapters);
        let unmatched = if setting.is_empty() {
            String::new()
        } else {
            format!("gpu.xplane_device '{setting}' matches no GPU, and ")
        };
        return Some(match fallback {
            None => format!(
                "{unmatched}XEarthLayer cannot tell which of {names} renders X-Plane, so it \
                 encodes on none of them: {XPLANE_GPU_HINT}"
            ),
            Some(gpu) => format!(
                "{unmatched}XEarthLayer cannot tell which of {names} renders X-Plane, and no \
                 other GPU is selected, so gpu encodes on the first one, {}: {XPLANE_GPU_HINT}",
                gpu.name
            ),
        });
    }
    (!setting.is_empty()).then(|| {
        format!(
            "gpu.xplane_device '{setting}' matches no GPU: taking X-Plane's to be {}; \
             {XPLANE_GPU_HINT}",
            xplane.describe(adapters)
        )
    })
}

/// The warnings of a resolution: the line about X-Plane's GPU
/// ([`xplane_warning`]), then `integrated`/`discrete` entries that found
/// no GPU but X-Plane's.
fn resolution_warnings(
    adapters: &[GpuAdapter],
    xplane_device: &str,
    devices: &GpuDevices,
    xplane: &XplaneGpu,
    skipped: &[String],
    fallback: Option<&GpuAdapter>,
) -> Vec<String> {
    let found_only = if matches!(xplane, XplaneGpu::OneOf { .. }) {
        "finds only GPUs that may be the one X-Plane renders with"
    } else {
        "finds no GPU but the one X-Plane renders with"
    };
    xplane_warning(adapters, xplane_device, devices, xplane, fallback)
        .into_iter()
        .chain(
            skipped
                .iter()
                .map(|entry| format!("gpu.devices entry '{entry}' {found_only}")),
        )
        .collect()
}

/// `found`, each with #203's warning when it is, or may be, X-Plane's,
/// worded for `kind` (`gpu` or `auto`); `warnings` are the plan's other
/// lines, so [`XPLANE_GPU_HINT`] is given once: on the first GPU that may
/// be X-Plane's when no line of `warnings` carries it.
fn planned(
    adapters: &[GpuAdapter],
    xplane: &XplaneGpu,
    found: &[usize],
    kind: CompressorKind,
    warnings: &[String],
) -> Vec<PlannedGpu> {
    // The hint goes on the first GPU that may be X-Plane's, and only when
    // no other line of the plan carries it.
    let hinted = (!warnings.iter().any(|w| w.contains(XPLANE_GPU_HINT)))
        .then(|| found.iter().copied().find(|&index| xplane.may_be(index)))
        .flatten();
    found
        .iter()
        .map(|&index| PlannedGpu {
            index,
            warning: xplane.may_be(index).then(|| {
                shared_gpu_warning(
                    &adapters[index],
                    matches!(xplane, XplaneGpu::Known { .. }),
                    SharedGpuWording {
                        auto: kind == CompressorKind::Auto,
                        hint: hinted == Some(index),
                    },
                )
            }),
        })
        .collect()
}

/// [`EncoderPolicy::plan_units`] of [`DefaultEncoderPolicy`] from the
/// settings as written (#475, #487): `xplane_device` is `gpu.xplane_device`,
/// `devices` is `gpu.devices`. What the `gpu-selection` preflight check and
/// `xearthlayer diagnostics` plan.
///
/// # Errors
///
/// `devices` that does not parse, or what `plan_units` refuses, as text
/// for the user.
pub fn plan_gpus(
    hw: &HardwareProfile,
    kind: CompressorKind,
    xplane_device: &str,
    devices: &str,
    apple: bool,
) -> Result<UnitPlan, String> {
    let devices = parse_gpu_devices(devices).map_err(|e| format!("gpu.devices {e}"))?;
    DefaultEncoderPolicy
        .plan_units(hw, kind, xplane_device, &devices, apple)
        .map_err(|e| e.to_string())
}

/// Plans what an encoder backend encodes on, from the host profile and
/// the `[gpu]` settings.
pub trait EncoderPolicy: Send + Sync {
    /// The GPUs `kind` encodes on (#475, #487), from `hw`, the GPU X-Plane
    /// renders with (`gpu.xplane_device`) and `gpu.devices`; `apple` when
    /// the host is a Mac, where the `[gpu]` settings are not read.
    ///
    /// # Errors
    ///
    /// For `gpu`: an entry that matches no GPU, or no GPU at all. Two
    /// entries of one adapter.
    fn plan_units(
        &self,
        hw: &HardwareProfile,
        kind: CompressorKind,
        xplane_device: &str,
        devices: &GpuDevices,
        apple: bool,
    ) -> Result<UnitPlan, GpuSelectError>;
}

/// The shipped rules: the CPU encoders plan no GPU; `gpu` and `auto` leave
/// X-Plane's GPU alone unless `gpu.devices` names it, and warn on each GPU
/// encoded on that is, or may be, X-Plane's. `auto` is never the default:
/// ISPC is, chosen where the compressor is read.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultEncoderPolicy;

impl EncoderPolicy for DefaultEncoderPolicy {
    fn plan_units(
        &self,
        hw: &HardwareProfile,
        kind: CompressorKind,
        xplane_device: &str,
        devices: &GpuDevices,
        apple: bool,
    ) -> Result<UnitPlan, GpuSelectError> {
        let adapters = &hw.adapters;
        match kind {
            CompressorKind::Software | CompressorKind::Ispc => Ok(UnitPlan::none()),
            // macOS: the CPU until testing shows otherwise (#475).
            CompressorKind::Auto if apple => Ok(UnitPlan {
                xplane: xplane_gpu(adapters, ""),
                note: Some(
                    "texture.compressor = auto encodes on the CPU on macOS: the Mac's one GPU \
                     is the one X-Plane renders with"
                        .to_string(),
                ),
                ..UnitPlan::none()
            }),
            // Every GPU `gpu.devices` selects that is not X-Plane's, unless
            // named; unlike `gpu`, never a fallback on X-Plane's GPU, and an
            // entry that matches nothing is passed over, warned.
            CompressorKind::Auto => {
                let xplane = xplane_gpu(adapters, xplane_device);
                let resolution = resolve_gpus(adapters, devices, &xplane)?;
                let mut warnings = resolution_warnings(
                    adapters,
                    xplane_device,
                    devices,
                    &xplane,
                    &resolution.skipped,
                    None,
                );
                warnings.extend(resolution.missing.iter().map(|entry| {
                    format!(
                        "gpu.devices entry '{entry}' matches no GPU; auto carries on without it"
                    )
                }));
                let note = resolution.found.is_empty().then(|| {
                    "texture.compressor = auto has no GPU to encode on: encoding on the CPU"
                        .to_string()
                });
                let gpus = planned(adapters, &xplane, &resolution.found, kind, &warnings);
                Ok(UnitPlan {
                    xplane,
                    gpus,
                    note,
                    warnings,
                })
            }
            // A Mac's one GPU renders X-Plane; `gpu`, a comparison mode,
            // uses it, warned. Its `[gpu]` settings are not read.
            CompressorKind::Gpu if apple => {
                let index = adapters
                    .iter()
                    .position(|a| matches!(a.kind, GpuKind::Integrated | GpuKind::Discrete))
                    .ok_or(GpuSelectError::NoneAvailable)?;
                let xplane = XplaneGpu::Known {
                    index,
                    assumed: true,
                };
                let gpus = planned(adapters, &xplane, &[index], kind, &[]);
                Ok(UnitPlan {
                    xplane,
                    gpus,
                    note: None,
                    warnings: Vec::new(),
                })
            }
            CompressorKind::Gpu => {
                let xplane = xplane_gpu(adapters, xplane_device);
                let resolution = resolve_gpus(adapters, devices, &xplane)?;
                if let Some(error) = resolution.missing_error(adapters) {
                    return Err(error);
                }
                let mut found = resolution.found;
                let mut fallback = None;
                if found.is_empty() {
                    // `gpu` encodes on a GPU: X-Plane's when no other is
                    // selected, as 0.5.1's `gpu_device` did.
                    let index = xplane.fallback().ok_or(GpuSelectError::NoneAvailable)?;
                    found.push(index);
                    fallback = Some(&adapters[index]);
                }
                let warnings = resolution_warnings(
                    adapters,
                    xplane_device,
                    devices,
                    &xplane,
                    &resolution.skipped,
                    fallback,
                );
                let gpus = planned(adapters, &xplane, &found, kind, &warnings);
                Ok(UnitPlan {
                    xplane,
                    gpus,
                    note: None,
                    warnings,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, kind: GpuKind) -> GpuAdapter {
        GpuAdapter {
            name: name.to_string(),
            kind,
            backend: "vulkan".to_string(),
            pci_bus: String::new(),
        }
    }

    fn apple_silicon() -> HardwareProfile {
        HardwareProfile::new(vec![GpuAdapter {
            name: "Apple M2 Max".to_string(),
            kind: GpuKind::Integrated,
            backend: "metal".to_string(),
            pci_bus: String::new(),
        }])
    }

    fn lone_discrete() -> HardwareProfile {
        HardwareProfile::new(vec![adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete)])
    }

    fn igpu_and_dgpu() -> HardwareProfile {
        HardwareProfile::new(vec![
            adapter("AMD Radeon 780M", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
        ])
    }

    #[test]
    fn compressor_kind_round_trips_through_its_config_value() {
        for (kind, name) in CompressorKind::ALL.into_iter().zip(CompressorKind::NAMES) {
            assert_eq!(kind.config_value(), name);
            assert_eq!(name.parse::<CompressorKind>(), Ok(kind));
            assert_eq!(kind.to_string(), kind.config_value());
        }
        assert_eq!(
            CompressorKind::NAMES,
            ["software", "ispc", "gpu", "auto"],
            "the order config.ini and the help list them in"
        );
        assert_eq!(" GPU ".parse::<CompressorKind>(), Ok(CompressorKind::Gpu));
        assert_eq!("Auto".parse::<CompressorKind>(), Ok(CompressorKind::Auto));
        for unknown in ["cuda", ""] {
            assert_eq!(
                unknown.parse::<CompressorKind>(),
                Err("must be one of: software, ispc, gpu, auto".to_string()),
                "{unknown:?}"
            );
        }
    }

    fn plan(
        hw: &HardwareProfile,
        xplane: &str,
        devices: &str,
        apple: bool,
    ) -> Result<UnitPlan, crate::system::GpuSelectError> {
        let devices = crate::system::parse_gpu_devices(devices).unwrap();
        DefaultEncoderPolicy.plan_units(hw, CompressorKind::Gpu, xplane, &devices, apple)
    }

    fn indices(plan: &UnitPlan) -> Vec<usize> {
        plan.gpus.iter().map(|g| g.index).collect()
    }

    /// `gpu` on a PC with both: the integrated GPU by default (X-Plane is
    /// assumed on the discrete one), without a warning.
    #[test]
    fn gpu_leaves_x_planes_gpu_alone_by_default() {
        let default = plan(&igpu_and_dgpu(), "", "auto", false).unwrap();
        assert_eq!(
            default.gpus,
            vec![PlannedGpu {
                index: 0,
                warning: None
            }]
        );
        assert_eq!(
            default.startup_line(&igpu_and_dgpu()),
            "X-Plane renders with NVIDIA GeForce RTX 4070 (assumed); XEarthLayer encodes on AMD Radeon 780M"
        );
    }

    /// What 0.5.1's `gpu_device` chose, `gpu` still chooses: `discrete`
    /// finds no GPU but X-Plane's, so it encodes on X-Plane's, warned
    /// (#203); a lone GPU is the sim's and warned, as before.
    #[test]
    fn gpu_falls_back_on_x_planes_gpu_with_a_warning() {
        let discrete = plan(&igpu_and_dgpu(), "", "discrete", false).unwrap();
        assert_eq!(indices(&discrete), vec![1]);
        let warning = discrete.gpus[0].warning.as_deref().expect("X-Plane's GPU");
        assert!(
            warning.contains("NVIDIA GeForce RTX 4070")
                && warning.contains("texture.compressor = ispc"),
            "{warning}"
        );
        assert_eq!(
            discrete.warnings.len(),
            1,
            "the skipped entry: {:?}",
            discrete.warnings
        );
        let lone = plan(&lone_discrete(), "", "integrated", false).unwrap_err();
        assert!(
            lone.to_string().contains("integrated"),
            "no integrated GPU at all: {lone}"
        );
        let lone = plan(&lone_discrete(), "", "auto", false).unwrap();
        assert_eq!(indices(&lone), vec![0]);
        assert!(lone.gpus[0].warning.is_some());
    }

    /// A 0.5.1 file's `discrete` on a host whose one discrete GPU is the
    /// only GPU: the entry is skipped (it is X-Plane's), and `gpu` encodes
    /// on X-Plane's GPU through the forced fallback, with #203's warning.
    #[test]
    fn discrete_on_a_lone_discrete_gpu_falls_back_on_it_with_a_warning() {
        let lone = plan(&lone_discrete(), "", "discrete", false).unwrap();
        assert_eq!(indices(&lone), vec![0]);
        assert_eq!(
            lone.xplane,
            crate::system::XplaneGpu::Known {
                index: 0,
                assumed: true
            }
        );
        let warning = lone.gpus[0].warning.as_deref().expect("X-Plane's GPU");
        assert!(warning.contains("NVIDIA GeForce RTX 4070"), "{warning}");
        assert_eq!(lone.warnings.len(), 1, "{:?}", lone.warnings);
        assert!(
            lone.warnings[0].contains("'discrete'"),
            "{:?}",
            lone.warnings
        );
    }

    /// Naming X-Plane's GPU is allowed, warned; a name that matches nothing
    /// is refused; an `xplane_device` that matches nothing says so and
    /// X-Plane's GPU is assumed in its place.
    #[test]
    fn gpu_takes_x_planes_gpu_only_by_name() {
        let named = plan(&igpu_and_dgpu(), "", "RTX 4070", false).unwrap();
        assert_eq!(indices(&named), vec![1]);
        assert!(named.gpus[0].warning.is_some());
        assert!(plan(&igpu_and_dgpu(), "", "Tesla", false).is_err());
        let unknown = plan(&igpu_and_dgpu(), "Tesla", "auto", false).unwrap();
        assert!(
            unknown.warnings.iter().any(|w| w.contains("Tesla")),
            "{:?}",
            unknown.warnings
        );
        assert_eq!(
            indices(&unknown),
            vec![0],
            "X-Plane's GPU assumed in its place"
        );
    }

    /// Several discrete GPUs and no `xplane_device`: `auto` uses none of
    /// them and says once how to tell XEarthLayer (#487).
    #[test]
    fn several_discrete_gpus_without_xplane_device_are_left_alone() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let undecided = plan(&hw, "", "auto", false).unwrap();
        assert_eq!(indices(&undecided), vec![1]);
        assert_eq!(undecided.warnings.len(), 1);
        assert!(
            undecided.warnings[0].contains("xearthlayer config gpu")
                && undecided.warnings[0].contains("gpu.xplane_device"),
            "{:?}",
            undecided.warnings
        );
        let told = plan(&hw, "RTX 5090", "auto", false).unwrap();
        assert_eq!(indices(&told), vec![1, 2]);
        assert!(told.warnings.is_empty());
    }

    /// A Mac has one GPU, X-Plane's: `gpu` uses it, warned, whatever the
    /// `[gpu]` settings say (they are not read there).
    #[test]
    fn gpu_on_a_mac_uses_its_one_gpu() {
        let mac = plan(&apple_silicon(), "anything", "Tesla", true).unwrap();
        assert_eq!(indices(&mac), vec![0]);
        assert!(mac.gpus[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("Apple M2 Max"));
    }

    /// Two discrete GPUs, no integrated one and no `xplane_device`: `gpu`
    /// falls back on the first discrete GPU, and every line says it is a
    /// guess, none that it encodes on none of them or on X-Plane's GPU for
    /// certain (#487).
    #[test]
    fn gpu_on_a_guessed_x_plane_gpu_says_it_is_a_guess() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let guessed = plan(&hw, "", "auto", false).unwrap();
        assert_eq!(
            guessed.xplane,
            crate::system::XplaneGpu::OneOf {
                indices: vec![0, 1],
                assumed: true
            }
        );
        assert_eq!(indices(&guessed), vec![0]);
        assert_eq!(
            guessed.warnings,
            vec![format!(
                "XEarthLayer cannot tell which of NVIDIA GeForce RTX 5090, NVIDIA GeForce \
                 RTX 4090 renders X-Plane, and no other GPU is selected, so gpu encodes on \
                 the first one, NVIDIA GeForce RTX 5090: {XPLANE_GPU_HINT}"
            )]
        );
        assert_eq!(
            guessed.gpus[0].warning.as_deref(),
            Some(
                "GPU encoding is on NVIDIA GeForce RTX 5090 (discrete), which may be the GPU \
                 X-Plane renders with: if it is, encoding will compete with the simulator for \
                 it. Set texture.compressor = ispc to encode on the CPU, or keep gpu only for \
                 prewarming while X-Plane is closed."
            )
        );
        for line in guessed.all_warnings() {
            assert!(!line.contains("none of them"), "{line}");
        }
        let listed = plan(&hw, "", "discrete", false).unwrap();
        assert_eq!(indices(&listed), vec![0]);
        assert_eq!(
            listed.warnings,
            vec![
                "gpu.devices entry 'discrete' finds only GPUs that may be the one X-Plane \
                 renders with"
                    .to_string()
            ]
        );
        assert!(listed.gpus[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("which may be the GPU X-Plane renders with"));
    }

    /// A GPU known to be X-Plane's, named or assumed, keeps #203's wording.
    #[test]
    fn a_known_x_plane_gpu_keeps_the_certain_wording() {
        let lone = plan(&lone_discrete(), "", "auto", false).unwrap();
        assert_eq!(
            lone.gpus[0].warning.as_deref(),
            Some(
                "GPU encoding is on NVIDIA GeForce RTX 4070 (discrete), the GPU X-Plane \
                 renders with: encoding will compete with the simulator for it. Set \
                 texture.compressor = ispc to encode on the CPU, or keep gpu only for \
                 prewarming while X-Plane is closed."
            )
        );
        let discrete = plan(&igpu_and_dgpu(), "", "discrete", false).unwrap();
        assert_eq!(
            discrete.warnings,
            vec![
                "gpu.devices entry 'discrete' finds no GPU but the one X-Plane renders with"
                    .to_string()
            ]
        );
    }

    /// Two discrete GPUs, no `xplane_device` and `devices = RTX 4090`: the
    /// GPU named may be X-Plane's. Under either mode its warning says how to
    /// tell XEarthLayer which GPU renders X-Plane (`config gpu`), the one
    /// line of the plan that does; under `auto` its advice is to take the
    /// GPU out of `gpu.devices`, never to keep `gpu` for prewarming, which
    /// is advice about the `gpu` mode.
    #[test]
    fn a_gpu_that_may_be_x_planes_says_how_to_tell_and_advises_for_its_mode() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let devices = crate::system::parse_gpu_devices("RTX 4090").unwrap();
        let warning = |kind| {
            let plan = DefaultEncoderPolicy
                .plan_units(&hw, kind, "", &devices, false)
                .unwrap();
            assert_eq!(indices(&plan), vec![1], "{kind}");
            let all = plan.all_warnings();
            assert_eq!(
                all.iter().filter(|w| w.contains(XPLANE_GPU_HINT)).count(),
                1,
                "{kind}: the hint once: {all:?}"
            );
            plan.gpus[0].warning.clone().expect("may be X-Plane's")
        };
        assert_eq!(
            warning(CompressorKind::Auto),
            format!(
                "GPU encoding is on NVIDIA GeForce RTX 4090 (discrete), which may be the GPU \
                 X-Plane renders with: if it is, encoding will compete with the simulator for \
                 it. Take it out of gpu.devices to leave it to X-Plane; {XPLANE_GPU_HINT}"
            )
        );
        assert_eq!(
            warning(CompressorKind::Gpu),
            format!(
                "GPU encoding is on NVIDIA GeForce RTX 4090 (discrete), which may be the GPU \
                 X-Plane renders with: if it is, encoding will compete with the simulator for \
                 it. Set texture.compressor = ispc to encode on the CPU, or keep gpu only for \
                 prewarming while X-Plane is closed; {XPLANE_GPU_HINT}"
            )
        );
    }

    /// Two discrete GPUs, no `xplane_device`, and `gpu.devices` naming
    /// both: each may be X-Plane's and carries #203's warning, but the plan
    /// says how to tell XEarthLayer which renders X-Plane once, on the
    /// first. Catches: the hint on every GPU that may be X-Plane's.
    #[test]
    fn the_hint_is_given_once_when_several_planned_gpus_may_be_x_planes() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let devices = crate::system::parse_gpu_devices("RTX 5090, RTX 4090").unwrap();
        for kind in [CompressorKind::Gpu, CompressorKind::Auto] {
            let plan = DefaultEncoderPolicy
                .plan_units(&hw, kind, "", &devices, false)
                .unwrap();
            assert_eq!(indices(&plan), vec![0, 1], "{kind}");
            assert!(
                plan.gpus.iter().all(|gpu| gpu.warning.is_some()),
                "{kind}: both may be X-Plane's: {plan:?}"
            );
            let all = plan.all_warnings();
            assert_eq!(
                all.iter().filter(|w| w.contains(XPLANE_GPU_HINT)).count(),
                1,
                "{kind}: the hint once: {all:?}"
            );
            assert!(
                plan.gpus[0]
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains(XPLANE_GPU_HINT)),
                "{kind}: on the first: {all:?}"
            );
        }
    }

    /// Under `auto` X-Plane's GPU is encoded on only when `gpu.devices`
    /// names it: the advice is to take it out, not to keep `gpu` for
    /// prewarming.
    #[test]
    fn auto_on_x_planes_named_gpu_advises_taking_it_out_of_gpu_devices() {
        let plan = auto(&igpu_and_dgpu(), "", "RTX 4070", false);
        assert_eq!(
            plan.gpus[0].warning.as_deref(),
            Some(
                "GPU encoding is on NVIDIA GeForce RTX 4070 (discrete), the GPU X-Plane \
                 renders with: encoding will compete with the simulator for it. Take it out \
                 of gpu.devices to leave it to X-Plane."
            )
        );
    }

    /// An integrated GPU beside several discrete ones is what `gpu` encodes
    /// on, and the undecided line then truly says none of the discrete.
    #[test]
    fn gpu_with_an_integrated_gpu_leaves_every_discrete_gpu_alone() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let undecided = plan(&hw, "", "auto", false).unwrap();
        assert_eq!(indices(&undecided), vec![1]);
        assert!(undecided.gpus[0].warning.is_none());
        assert!(
            undecided.warnings[0].contains("encodes on none of them"),
            "{:?}",
            undecided.warnings
        );
    }

    #[test]
    fn the_cpu_encoders_plan_no_gpu() {
        for kind in [CompressorKind::Ispc, CompressorKind::Software] {
            let none = DefaultEncoderPolicy
                .plan_units(
                    &igpu_and_dgpu(),
                    kind,
                    "",
                    &crate::system::GpuDevices::Auto,
                    false,
                )
                .unwrap();
            assert!(none.gpus.is_empty() && none.note.is_none() && none.warnings.is_empty());
        }
    }

    /// `gpu` and `auto` encode on compute units; `auto` needs no adapter on
    /// a Mac, where it encodes on the CPU (#475).
    #[test]
    fn gpu_and_auto_encode_on_compute_units_and_auto_needs_no_adapter_on_a_mac() {
        for (kind, scheduled, pc, mac) in [
            (CompressorKind::Software, false, false, false),
            (CompressorKind::Ispc, false, false, false),
            (CompressorKind::Gpu, true, true, true),
            (CompressorKind::Auto, true, true, false),
        ] {
            assert_eq!(kind.is_scheduled(), scheduled, "{kind}");
            assert_eq!(kind.needs_adapters(false), pc, "{kind}");
            assert_eq!(kind.needs_adapters(true), mac, "{kind}");
        }
    }

    fn auto(hw: &HardwareProfile, xplane: &str, devices: &str, apple: bool) -> UnitPlan {
        let devices = crate::system::parse_gpu_devices(devices).unwrap();
        DefaultEncoderPolicy
            .plan_units(hw, CompressorKind::Auto, xplane, &devices, apple)
            .unwrap()
    }

    /// `auto` encodes on the GPUs that are not X-Plane's, unwarned.
    #[test]
    fn auto_takes_every_gpu_but_x_planes() {
        let plan = auto(&igpu_and_dgpu(), "", "auto", false);
        assert_eq!(
            plan.gpus,
            vec![PlannedGpu {
                index: 0,
                warning: None
            }]
        );
        assert!(plan.note.is_none());
    }

    /// With nothing but X-Plane's GPU, `auto` runs on the CPU and says so
    /// (#487): unlike `gpu`, it never falls back on X-Plane's GPU.
    #[test]
    fn auto_without_a_gpu_of_its_own_encodes_on_the_cpu_and_says_why() {
        for (hw, devices) in [
            (lone_discrete(), "auto"),
            (igpu_and_dgpu(), "discrete"),
            (igpu_and_dgpu(), "Tesla"),
        ] {
            let plan = auto(&hw, "", devices, false);
            assert!(plan.gpus.is_empty(), "{devices} on {hw:?}");
            let note = plan.note.expect("says so");
            assert!(note.contains("CPU"), "{note}");
        }
        let tesla = auto(&igpu_and_dgpu(), "", "Tesla, integrated", false);
        assert_eq!(tesla.gpus.len(), 1, "a missing entry is passed over");
        assert!(
            tesla.warnings.iter().any(|w| w.contains("Tesla")),
            "{:?}",
            tesla.warnings
        );
    }

    /// Naming X-Plane's GPU is the one way `auto` encodes on it, warned.
    #[test]
    fn auto_takes_x_planes_gpu_only_when_named() {
        let plan = auto(&igpu_and_dgpu(), "", "RTX 4070", false);
        assert_eq!(plan.gpus.len(), 1);
        assert!(plan.gpus[0].warning.is_some());
    }

    /// Several discrete GPUs and no `xplane_device`: `auto` encodes on none
    /// of them, saying how to tell XEarthLayer which is X-Plane's, and on
    /// the CPU alone when no other GPU is there (#487).
    #[test]
    fn auto_with_several_discrete_gpus_and_no_xplane_device_leaves_them_alone() {
        let two = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let undecided = auto(&two, "", "auto", false);
        assert!(undecided.gpus.is_empty());
        assert!(
            undecided
                .warnings
                .iter()
                .any(|w| w.contains("xearthlayer config gpu")
                    && w.ends_with("or set gpu.xplane_device, to say which GPU renders X-Plane")),
            "{:?}",
            undecided.warnings
        );
        assert!(undecided.note.is_some_and(|note| note.contains("CPU")));
        let told = auto(&two, "RTX 5090", "auto", false);
        assert_eq!(indices(&told), vec![1]);
        assert!(told.warnings.is_empty() && told.note.is_none());
    }

    /// On a Mac `auto` means the CPU until testing shows otherwise (#475),
    /// planned with or without the adapters: the `gpu-selection` check
    /// plans it with none, as nothing is enumerated there, and its startup
    /// line then names no GPU.
    #[test]
    fn auto_on_a_mac_encodes_on_the_cpu() {
        let plan = auto(&apple_silicon(), "", "auto", true);
        assert!(plan.gpus.is_empty());
        assert_eq!(
            plan.startup_line(&apple_silicon()),
            "X-Plane renders with Apple M2 Max (assumed); XEarthLayer encodes on the CPU alone"
        );
        assert!(plan.note.expect("says so").contains("macOS"));
        let unseen = auto(&HardwareProfile::default(), "", "auto", true);
        assert!(unseen.gpus.is_empty());
        assert!(unseen
            .note
            .as_deref()
            .is_some_and(|note| note.contains("macOS")));
        assert_eq!(
            unseen.startup_line(&HardwareProfile::default()),
            "XEarthLayer encodes on the CPU alone"
        );
    }

    /// Every warning a plan carries, for the `gpu-selection` check, in
    /// order: what the settings left unclear, then #203's warning per GPU,
    /// then the note. Here the `discrete` entry skipped, then the warning
    /// on X-Plane's GPU, which `gpu` falls back on.
    #[test]
    fn a_plans_warnings_are_its_settings_then_its_gpus_then_its_note() {
        let discrete = plan(&igpu_and_dgpu(), "", "discrete", false).unwrap();
        let all = discrete.all_warnings();
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all[0].contains("'discrete'"), "{all:?}");
        assert!(
            all[1].contains("NVIDIA GeForce RTX 4070")
                && all[1].contains("texture.compressor = ispc"),
            "{all:?}"
        );
        assert!(plan(&igpu_and_dgpu(), "", "auto", false)
            .unwrap()
            .all_warnings()
            .is_empty());
        let noted = UnitPlan {
            note: Some("why".to_string()),
            ..UnitPlan::none()
        };
        assert_eq!(noted.all_warnings(), vec!["why".to_string()]);
    }

    /// The settings as written: `devices` parsed, then planned; a list the
    /// parser refuses names the setting, and a refused plan lists the
    /// adapters there are.
    #[test]
    fn plan_gpus_plans_from_the_settings_as_written() {
        let planned = plan_gpus(
            &igpu_and_dgpu(),
            CompressorKind::Gpu,
            "",
            "integrated",
            false,
        )
        .unwrap();
        assert_eq!(indices(&planned), vec![0]);
        let error = plan_gpus(
            &igpu_and_dgpu(),
            CompressorKind::Gpu,
            "",
            "Radeon, radeon",
            false,
        )
        .unwrap_err();
        assert!(error.starts_with("gpu.devices"), "{error}");
        let error =
            plan_gpus(&igpu_and_dgpu(), CompressorKind::Gpu, "", "Tesla", false).unwrap_err();
        assert!(
            error.contains("Tesla") && error.contains("AMD Radeon 780M"),
            "{error}"
        );
    }

    /// `xplane_device` that matches several GPUs (a keyword, a part of two
    /// names) leaves each alone and says how to name one (#487). Catches: a
    /// first-match guess, a silent set.
    #[test]
    fn an_xplane_device_that_matches_several_gpus_leaves_each_alone() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for setting in ["discrete", "NVIDIA"] {
            let plan = plan(&hw, setting, "auto", false).unwrap();
            assert_eq!(indices(&plan), vec![1], "{setting}");
            assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
            assert!(
                plan.warnings[0].contains(&format!("gpu.xplane_device '{setting}' matches"))
                    && plan.warnings[0].ends_with(XPLANE_GPU_HINT),
                "{:?}",
                plan.warnings
            );
        }
    }

    /// Two GPUs of one name: the startup line tells them apart by address,
    /// and a `pci:` X-Plane GPU leaves the other to XEarthLayer (#487).
    #[test]
    fn the_startup_line_tells_two_gpus_of_one_name_apart() {
        let at = |bus: &str| GpuAdapter {
            pci_bus: bus.to_string(),
            ..adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete)
        };
        let hw = HardwareProfile::new(vec![at("0000:01:00.0"), at("0000:02:00.0")]);
        let plan = plan(&hw, "pci:0000:01:00.0", "auto", false).unwrap();
        assert_eq!(indices(&plan), vec![1]);
        assert!(plan.all_warnings().is_empty(), "{:?}", plan.all_warnings());
        assert_eq!(
            plan.startup_line(&hw),
            "X-Plane renders with NVIDIA GeForce RTX 4090 (0000:01:00.0); XEarthLayer \
             encodes on NVIDIA GeForce RTX 4090 (0000:02:00.0)"
        );
    }

    /// `gpu.devices` with a name several GPUs share: the one X-Plane does
    /// not render with, unwarned; X-Plane's own name still selects it,
    /// warned (#487).
    #[test]
    fn a_shared_name_in_gpu_devices_never_lands_on_x_planes_gpu_when_another_matches() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("AMD Radeon Graphics", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for kind in [CompressorKind::Gpu, CompressorKind::Auto] {
            let devices = crate::system::parse_gpu_devices("NVIDIA").unwrap();
            let shared = DefaultEncoderPolicy
                .plan_units(&hw, kind, "RTX 5090", &devices, false)
                .unwrap();
            assert_eq!(indices(&shared), vec![2], "{kind}");
            assert!(
                shared.all_warnings().is_empty(),
                "{:?}",
                shared.all_warnings()
            );
        }
        let own = plan(&hw, "RTX 5090", "RTX 5090", false).unwrap();
        assert_eq!(indices(&own), vec![0]);
        assert!(
            own.gpus[0].warning.is_some(),
            "X-Plane's GPU, named: warned"
        );
    }

    /// An `xplane_device` that matches no GPU on a host whose assumed X-Plane
    /// GPU is several: one line, not two (#487).
    #[test]
    fn an_unmatched_xplane_device_with_an_undecided_assumption_warns_once() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        for setting in ["Tesla", "pci:0000:09:00.0"] {
            let none = auto(&hw, setting, "auto", false);
            assert_eq!(none.warnings.len(), 1, "{:?}", none.warnings);
            assert!(
                none.warnings[0].contains(&format!("'{setting}' matches no GPU"))
                    && none.warnings[0].contains("encodes on none of them")
                    && none.warnings[0].ends_with(XPLANE_GPU_HINT),
                "{:?}",
                none.warnings
            );
            let gpu = plan(&hw, setting, "auto", false).unwrap();
            assert_eq!(gpu.warnings.len(), 1, "{:?}", gpu.warnings);
            assert!(
                gpu.warnings[0].contains(&format!("'{setting}' matches no GPU"))
                    && gpu.warnings[0].contains("gpu encodes on the first one"),
                "{:?}",
                gpu.warnings
            );
        }
    }

    /// `xplane_device` that matches only a software rasteriser matches no
    /// GPU: the assumption stands in, and the plan says so (#487).
    #[test]
    fn an_xplane_device_matching_only_llvmpipe_is_warned_as_matching_no_gpu() {
        let hw = HardwareProfile::new(vec![
            adapter("AMD Radeon 780M", GpuKind::Integrated),
            adapter("NVIDIA GeForce RTX 4070", GpuKind::Discrete),
            adapter("llvmpipe (LLVM 17)", GpuKind::Cpu),
        ]);
        let plan = auto(&hw, "llvmpipe", "auto", false);
        assert_eq!(indices(&plan), vec![0]);
        assert_eq!(
            plan.warnings,
            vec![format!(
                "gpu.xplane_device 'llvmpipe' matches no GPU: taking X-Plane's to be NVIDIA \
                     GeForce RTX 4070 (assumed); {XPLANE_GPU_HINT}"
            )]
        );
    }

    /// `gpu` with an `xplane_device` that matches several GPUs and nothing
    /// else selected: the setting's line and #203's agree that the GPU
    /// encoded on may be X-Plane's (#487).
    #[test]
    fn gpu_on_a_matched_set_falls_back_on_the_first_and_says_so() {
        let hw = HardwareProfile::new(vec![
            adapter("NVIDIA GeForce RTX 5090", GpuKind::Discrete),
            adapter("NVIDIA GeForce RTX 4090", GpuKind::Discrete),
        ]);
        let fallen = plan(&hw, "discrete", "auto", false).unwrap();
        assert_eq!(indices(&fallen), vec![0]);
        assert_eq!(
            fallen.warnings,
            vec![format!(
                "gpu.xplane_device 'discrete' matches NVIDIA GeForce RTX 5090, NVIDIA GeForce \
                 RTX 4090, any of which may be X-Plane's, and no other GPU is selected, so gpu \
                 encodes on the first of them, NVIDIA GeForce RTX 5090: {XPLANE_GPU_HINT}"
            )]
        );
        assert!(fallen.gpus[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("which may be the GPU X-Plane renders with"));
    }
}
