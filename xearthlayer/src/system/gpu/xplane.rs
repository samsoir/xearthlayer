//! X-Plane's GPU, which XEarthLayer leaves alone, and the GPUs
//! `gpu.devices` selects beside it (#487).

use super::adapter::{is_real_gpu, GpuAdapter, GpuKind};
use super::selector::{keyword_kind, list_adapters, matching_adapters, GpuDevices, GpuSelectError};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::gpu::fixtures::*;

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
}
