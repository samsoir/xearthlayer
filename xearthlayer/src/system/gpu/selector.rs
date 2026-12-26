//! The selector grammar of `gpu.xplane_device` and `gpu.devices` (#487):
//! `integrated`, `discrete`, a `pci:` address or a name, and what each
//! matches.

use thiserror::Error;

use super::adapter::{GpuAdapter, GpuKind};

/// Errors from resolving `gpu.devices` on the host's adapters
/// ([`resolve_gpus`](super::resolve_gpus), the encoder policy's plan).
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

/// The adapters as the selection errors list them, one per line.
pub(super) fn list_adapters(adapters: &[GpuAdapter]) -> String {
    adapters
        .iter()
        .map(|a| format!("  - {a}"))
        .collect::<Vec<_>>()
        .join("\n")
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
/// X-Plane's GPU is all of them ([`xplane_gpu`](super::xplane_gpu)); a `gpu.devices` entry and
/// 0.5.1's `texture.gpu_device` took the first.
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

/// The kind `integrated` or `discrete` names, else `None` (a name).
pub(super) fn keyword_kind(selector: &str) -> Option<GpuKind> {
    match selector.to_lowercase().as_str() {
        "integrated" => Some(GpuKind::Integrated),
        "discrete" => Some(GpuKind::Discrete),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::gpu::fixtures::*;
    use crate::system::gpu::{resolve_gpus, xplane_gpu, XplaneGpu};

    /// The index of the first adapter `selector` matches
    /// ([`matching_adapters`]), or `None`: what an entry of `gpu.devices`
    /// takes when X-Plane's GPU is not among its matches.
    fn select_index(adapters: &[GpuAdapter], selector: &str) -> Option<usize> {
        matching_adapters(adapters, selector).first().copied()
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
        // that pairs the wizard (config_value) with what the plan
        // selects (the first of matching_adapters).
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

    /// An empty selector matches no adapter (#487): it names nothing.
    #[test]
    fn an_empty_selector_matches_nothing() {
        let twins = twin_4090s();
        for selector in ["", "   "] {
            assert!(
                matching_adapters(&twins, selector).is_empty(),
                "{selector:?}"
            );
        }
    }
}
